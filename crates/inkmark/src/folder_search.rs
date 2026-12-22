//! Search across the open folder. File names are matched first. File
//! contents are read on a worker thread, the same way a full parse is:
//! the UI only sends the query and draws whatever has come back.

use std::borrow::Cow;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, FontId, Key, Modifiers, RichText, ScrollArea, Sense, TextEdit};
use inkmark_buffer::find::{Finder, SearchOptions};
use inkmark_buffer::{Document, Rope};
use inkmark_files::{NoteFile, walk_notes_bounded};
use inkmark_view::keys::{Action, KeyMap, Scope};
use inkmark_view::theme;

const QUERY: &str = "folder_query";

/// Same quiet gap as a full parse before the worker starts.
const DEBOUNCE: Duration = Duration::from_millis(24);

/// The find bar's cap. Past this, further matches are not stored.
const MATCH_CAP: usize = 50_000;

/// A note larger than this is still a file-name hit, and its text is not read.
const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum characters shown in a content-hit preview snippet.
const PREVIEW_MAX_CHARS: usize = 80;

/// Maximum bytes stored in `ContentHit::text` (floored to a UTF-8 char boundary).
/// Bounds memory on megabyte matches (e.g. `(?s).*`) while `locate_match` uses
/// the prefix plus `range.len()` to locate truncated hits.
const MAX_HIT_TEXT_BYTES: usize = 256;

const ROW_H: f32 = 22.0;

/// ScrollArea salt for the result list. Arrow-key scrolling reads the same id.
const LIST_ID: &str = "folder_search";

/// What the user asked to open from a result row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SearchOpen {
    File(PathBuf),
    Match {
        path: PathBuf,
        range: Range<usize>,
        /// Prefix of the bytes the match covered when it was found (capped at
        /// `MAX_HIT_TEXT_BYTES` on a UTF-8 boundary).
        text: String,
    },
}

/// A search row the user asked to open. `pin` is `pin_search_result`
/// or a middle click on the row.
pub(crate) struct SearchChoice {
    pub open: SearchOpen,
    pub pin: bool,
}

pub(crate) struct SearchFrame {
    pub body_top: f32,
    pub open: Option<SearchChoice>,
    pub showing_results: bool,
    pub closed: bool,
}

struct NameHit {
    path: PathBuf,
    relative: String,
}

struct ContentHit {
    path: PathBuf,
    relative: String,
    range: Range<usize>,
    /// Matched bytes, capped at `MAX_HIT_TEXT_BYTES` on a UTF-8 boundary. A
    /// later edit can move the range; this prefix and `range.len()` locate it.
    text: String,
    preview: String,
}

#[cfg(test)]
struct ContentList {
    hits: Vec<ContentHit>,
    complete: bool,
}

struct Job {
    generation: u64,
    root: PathBuf,
    query: String,
    case_sensitive: bool,
    regex: bool,
    show_all: bool,
}

enum Report {
    Names {
        generation: u64,
        hits: Vec<NameHit>,
    },
    Content {
        generation: u64,
        hits: Vec<ContentHit>,
        /// This batch is the last one for the pass.
        done: bool,
        complete: bool,
    },
    Failed {
        generation: u64,
        message: String,
    },
}

pub(crate) struct FolderSearch {
    open: bool,
    query: String,
    case_sensitive: bool,
    regex: bool,
    error: Option<String>,
    pending_focus: bool,
    select_query: bool,
    root: PathBuf,
    show_all: bool,
    names: Vec<NameHit>,
    contents: Vec<ContentHit>,
    names_done: bool,
    content_done: bool,
    content_complete: bool,
    scanning: bool,
    selected: usize,
    scroll_to: Option<usize>,
    dirty: bool,
    last_edit: Instant,
    generation: u64,
    cancel: Arc<AtomicU64>,
    jobs: Sender<Job>,
    reports: Receiver<Report>,
}

impl FolderSearch {
    pub(crate) fn new(root: PathBuf, on_result: impl Fn() + Send + 'static) -> Self {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (reports_tx, reports) = mpsc::channel();
        let cancel = Arc::new(AtomicU64::new(0));
        let worker_cancel = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("inkmark-search".into())
            .spawn(move || worker(jobs_rx, reports_tx, worker_cancel, on_result))
            .expect("spawn search thread");
        Self {
            open: false,
            query: String::new(),
            case_sensitive: false,
            regex: false,
            error: None,
            pending_focus: false,
            select_query: false,
            root,
            show_all: false,
            names: Vec::new(),
            contents: Vec::new(),
            names_done: false,
            content_done: false,
            content_complete: true,
            scanning: false,
            selected: 0,
            scroll_to: None,
            dirty: false,
            last_edit: Instant::now(),
            generation: 0,
            cancel,
            jobs: jobs_tx,
            reports,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// Ctrl+Shift+F. A query already typed is searched again, so a note
    /// added while the bar was closed is included.
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.pending_focus = true;
        self.select_query = !self.query.is_empty();
        if !self.query.is_empty() {
            self.dirty = true;
            self.last_edit = Instant::now()
                .checked_sub(DEBOUNCE)
                .unwrap_or(self.last_edit);
        }
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.stop();
    }

    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The query is empty, the pattern was rejected, or both passes for this
    /// query have landed. A keystroke still inside the debounce, or a worker
    /// that has not reported yet, is not settled: the rows on screen can
    /// still belong to the previous query.
    #[cfg(test)]
    pub(crate) fn settled(&self) -> bool {
        !self.dirty
            && !self.scanning
            && (self.query.is_empty()
                || self.error.is_some()
                || (self.names_done && self.content_done))
    }

    /// The field, then the list. `body_top` is where the sidebar's rows go.
    pub(crate) fn show_bar(
        &mut self,
        ui: &mut egui::Ui,
        root: &Path,
        show_all: bool,
        modal: bool,
        keys: &KeyMap,
    ) -> SearchFrame {
        if self.root != root || self.show_all != show_all {
            self.root = root.to_path_buf();
            self.show_all = show_all;
            if !self.query.is_empty() {
                self.dirty = true;
                self.last_edit = Instant::now()
                    .checked_sub(DEBOUNCE)
                    .unwrap_or(self.last_edit);
            }
        }

        let query_id = egui::Id::unique(QUERY);
        let query_focused = ui.memory(|m| m.has_focus(query_id));
        let showing = self.showing_results();
        let (escape, enter, pin_enter, up, down) = ui.input_mut(|input| {
            let steer = query_focused && showing;
            // Search-scope chords come from the binding table. Take them
            // before hardcoded Enter (open an unpinned preview) and Escape
            // (close the bar). Otherwise `pin_search_result = "Enter"` is
            // accepted and still opens a preview, and an Escape binding
            // never runs.
            let pin_enter = steer
                && keys
                    .consume(input, Scope::Search)
                    .contains(&Action::PinSearchResult);
            let escape = if modal {
                false
            } else {
                input.consume_key(Modifiers::NONE, Key::Escape)
            };
            (
                escape,
                steer && input.consume_key(Modifiers::NONE, Key::Enter),
                pin_enter,
                steer && input.consume_key(Modifiers::NONE, Key::ArrowUp),
                steer && input.consume_key(Modifiers::NONE, Key::ArrowDown),
            )
        });
        if escape {
            return SearchFrame {
                body_top: ui.cursor().min.y,
                open: None,
                showing_results: false,
                closed: true,
            };
        }

        let before = (self.query.clone(), self.case_sensitive, self.regex);
        ui.add_space(4.0);
        // Escape is this bar's key (close, or a search binding such as
        // `pin_search_result`). The default filter lets egui drop focus on
        // Escape before this function reads the key, so the binding never
        // runs and the close path sees an unfocused field.
        let edit = ui
            .horizontal(|ui| {
                show_field(
                    ui,
                    TextEdit::singleline(&mut self.query)
                        .id(query_id)
                        .desired_width(ui.available_width())
                        .hint_text("Search this folder")
                        .event_filter(egui::EventFilter {
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: true,
                            ..Default::default()
                        }),
                )
            })
            .inner;
        if self.select_query {
            self.select_query = false;
            select_all(&edit, ui.ctx(), query_id, self.query.chars().count());
        }
        if self.pending_focus {
            self.pending_focus = false;
            ui.memory_mut(|m| m.request_focus(query_id));
        }
        ui.horizontal(|ui| {
            if ui
                .selectable_label(self.case_sensitive, "Match case")
                .clicked()
            {
                self.case_sensitive ^= true;
            }
            if ui.selectable_label(self.regex, "Regex").clicked() {
                self.regex ^= true;
            }
        });
        ui.separator();
        if before != (self.query.clone(), self.case_sensitive, self.regex) {
            self.dirty = true;
            self.last_edit = Instant::now();
            self.selected = 0;
        }
        self.pump(ui.ctx());

        let mut open = None;
        if up && self.hit_count() > 0 {
            self.selected = self.selected.saturating_sub(1);
            self.scroll_to = self.row_of(self.selected);
        }
        if down && self.hit_count() > 0 {
            let last = self.hit_count() - 1;
            if self.selected < last {
                self.selected += 1;
            }
            self.scroll_to = self.row_of(self.selected);
        }
        // The rows can still belong to the previous query while this one
        // waits out the debounce. Opening one would land on that old hit.
        // Enter opens unpinned only when no search chord already took it.
        if !self.dirty && (pin_enter || enter) {
            open = self.open_hit(self.selected).map(|open| SearchChoice {
                open,
                pin: pin_enter,
            });
        }
        SearchFrame {
            body_top: ui.cursor().min.y,
            open,
            showing_results: self.showing_results(),
            closed: false,
        }
    }

    pub(crate) fn show_results(&mut self, ui: &mut egui::Ui) -> Option<SearchChoice> {
        let colors = theme::current(ui.ctx());
        if let Some(error) = &self.error {
            ui.label(RichText::new(error).color(colors.error));
            return None;
        }
        let shape = self.shape();
        let layout = list_layout(&shape);
        let scroll_to = self.scroll_to.take();
        let selected = self.selected;
        let clicked = ui
            .scope(|ui| {
                // The file tree does this too. Row stride is then `ROW_H`,
                // which is what the arrow keys scroll by.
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
                let mut clicked: Option<(usize, bool)> = None;
                area.show_rows(ui, ROW_H, layout.count, |ui, range| {
                    for index in range {
                        let Some(slot) = slot_at(&layout, index) else {
                            continue;
                        };
                        let width = ui.available_width();
                        if !width.is_finite() {
                            continue;
                        }
                        let hit = match slot {
                            Slot::Hit(hit) => Some(hit),
                            _ => None,
                        };
                        let sense = if hit.is_some() {
                            Sense::click()
                        } else {
                            Sense::hover()
                        };
                        let (rect, response) =
                            ui.allocate_exact_size(egui::vec2(width, ROW_H), sense);
                        if hit.is_some_and(|hit| hit == selected) {
                            ui.painter().rect_filled(rect, 0.0, colors.selection);
                        }
                        let color = if hit.is_some() {
                            colors.text
                        } else {
                            colors.markup
                        };
                        let galley = fit_label(
                            ui,
                            self.slot_label(&shape, slot),
                            FontId::proportional(13.0),
                            color,
                            (rect.width() - 16.0).max(0.0),
                        );
                        let pos =
                            egui::pos2(rect.left() + 8.0, rect.center().y - galley.size().y * 0.5);
                        ui.painter().galley(pos, galley, color);
                        if let Some(hit) = hit {
                            // The overlay lists this as "Middle click a search result".
                            if response.middle_clicked() {
                                clicked = Some((hit, true));
                            } else if response.clicked() {
                                clicked = Some((hit, false));
                            }
                        }
                    }
                });
                clicked
            })
            .inner;
        clicked.and_then(|(index, pin)| {
            if self.dirty {
                return None;
            }
            self.selected = index;
            self.open_hit(index).map(|open| SearchChoice { open, pin })
        })
    }

    fn showing_results(&self) -> bool {
        !self.query.is_empty()
    }

    fn pump(&mut self, ctx: &egui::Context) {
        self.recv();
        if self.dirty {
            self.dirty = false;
            if self.query.is_empty() {
                self.stop();
                self.clear_hits();
                self.error = None;
            } else if let Err(error) = Finder::compile(&self.query, self.options()) {
                self.stop();
                self.clear_hits();
                self.error = Some(error);
            } else {
                self.error = None;
                let quiet = Instant::now().saturating_duration_since(self.last_edit);
                if quiet < DEBOUNCE {
                    self.dirty = true;
                    ctx.request_repaint_after(DEBOUNCE - quiet);
                } else {
                    self.send();
                }
            }
        }
        if self.scanning {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn recv(&mut self) {
        while let Ok(report) = self.reports.try_recv() {
            match report {
                Report::Names { generation, hits } if generation == self.generation => {
                    self.names = hits;
                    self.names_done = true;
                    self.clamp_selection();
                }
                Report::Content {
                    generation,
                    hits,
                    done,
                    complete,
                } if generation == self.generation => {
                    self.contents.extend(hits);
                    if done {
                        self.content_done = true;
                        self.content_complete = complete;
                        self.scanning = false;
                    }
                    self.clamp_selection();
                }
                Report::Failed {
                    generation,
                    message,
                } if generation == self.generation => {
                    self.clear_hits();
                    self.error = Some(message);
                    self.names_done = true;
                    self.content_done = true;
                    self.scanning = false;
                }
                _ => {}
            }
        }
    }

    fn send(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel.store(self.generation, Ordering::Release);
        self.clear_hits();
        self.names_done = false;
        self.content_done = false;
        self.content_complete = true;
        self.scanning = true;
        let _ = self.jobs.send(Job {
            generation: self.generation,
            root: self.root.clone(),
            query: self.query.clone(),
            case_sensitive: self.case_sensitive,
            regex: self.regex,
            show_all: self.show_all,
        });
    }

    fn stop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel.store(self.generation, Ordering::Release);
        self.scanning = false;
    }

    fn clear_hits(&mut self) {
        self.names.clear();
        self.contents.clear();
        self.names_done = false;
        self.content_done = false;
        self.content_complete = true;
        self.selected = 0;
    }

    fn options(&self) -> SearchOptions {
        SearchOptions {
            case_sensitive: self.case_sensitive,
            regex: self.regex,
        }
    }

    fn hit_count(&self) -> usize {
        self.names.len() + self.contents.len()
    }

    fn clamp_selection(&mut self) {
        let count = self.hit_count();
        if count == 0 {
            self.selected = 0;
        } else if self.selected >= count {
            self.selected = count - 1;
        }
    }

    fn open_hit(&self, index: usize) -> Option<SearchOpen> {
        if let Some(hit) = self.names.get(index) {
            return Some(SearchOpen::File(hit.path.clone()));
        }
        let content = index.checked_sub(self.names.len())?;
        let hit = self.contents.get(content)?;
        Some(SearchOpen::Match {
            path: hit.path.clone(),
            range: hit.range.clone(),
            text: hit.text.clone(),
        })
    }

    fn shape(&self) -> Shape {
        Shape {
            names_done: self.names_done,
            content_done: self.content_done,
            content_complete: self.content_complete,
            names: self.names.len(),
            contents: self.contents.len(),
        }
    }

    fn row_of(&self, hit: usize) -> Option<usize> {
        hit_row(&list_layout(&self.shape()), hit)
    }

    fn slot_label(&self, shape: &Shape, slot: Slot) -> String {
        match slot {
            Slot::Searching => "Searching…".into(),
            Slot::NoMatches => "No matches".into(),
            Slot::FilesHeader => format!("Files ({})", shape.names),
            Slot::NoFileNames => "No file names".into(),
            Slot::InFilesHeader => {
                if !shape.content_done && shape.contents == 0 {
                    "In files".into()
                } else if shape.content_done && !shape.content_complete {
                    format!("In files ({}+)", shape.contents)
                } else {
                    format!("In files ({})", shape.contents)
                }
            }
            Slot::SearchingContents => "Searching file contents…".into(),
            Slot::NoContentMatches => "No matches in files".into(),
            Slot::MoreNotListed => "More matches are not listed".into(),
            Slot::Hit(index) => self.hit_label(index),
        }
    }

    fn hit_label(&self, index: usize) -> String {
        if let Some(hit) = self.names.get(index) {
            return hit.relative.clone();
        }
        self.contents
            .get(index - self.names.len())
            .map(content_label)
            .unwrap_or_default()
    }

    /// Where `text` sits in `doc` now. The recorded range wins when those
    /// bytes are still that match. Otherwise the nearest match of the same
    /// text is used. `None` when that text is no longer a match, so a click
    /// does not select some other span.
    pub(crate) fn locate(
        &self,
        doc: &Document,
        range: Range<usize>,
        text: &str,
    ) -> Option<Range<usize>> {
        let finder = Finder::compile(&self.query, self.options()).ok()?;
        locate_match(doc, &finder, range, text)
    }
}

impl Drop for FolderSearch {
    fn drop(&mut self) {
        // The worker is blocked in a walk or on the channel. A new generation
        // ends the walk; dropping the sender ends the channel.
        self.cancel.fetch_add(1, Ordering::Release);
    }
}

fn worker(
    jobs: Receiver<Job>,
    reports: Sender<Report>,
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
        run_job(&job, &cancel, &reports, &on_result);
    }
}

fn run_job(job: &Job, cancel: &AtomicU64, reports: &Sender<Report>, on_result: &impl Fn()) {
    let live = || cancel.load(Ordering::Acquire) == job.generation;
    if !live() {
        return;
    }
    let finder = match Finder::compile(
        &job.query,
        SearchOptions {
            case_sensitive: job.case_sensitive,
            regex: job.regex,
        },
    ) {
        Ok(finder) => finder,
        Err(message) => {
            let _ = reports.send(Report::Failed {
                generation: job.generation,
                message,
            });
            on_result();
            return;
        }
    };
    let walk = match walk_notes_bounded(&job.root, job.show_all, Some((cancel, job.generation))) {
        Ok(walk) => walk,
        Err(error) if error.kind() == ErrorKind::Interrupted => return,
        Err(error) => {
            let _ = reports.send(Report::Failed {
                generation: job.generation,
                message: error.to_string(),
            });
            on_result();
            return;
        }
    };
    let notes = walk.notes;
    if !live() {
        return;
    }
    // Names go out before any file is read, so the list can show them while
    // the content pass is still walking.
    let _ = reports.send(Report::Names {
        generation: job.generation,
        hits: filename_hits(&notes, &finder),
    });
    on_result();
    if !live() {
        return;
    }
    // Each file's matches go out as they are read. The last batch says the
    // pass is finished, including when nothing matched.
    let _ = scan_contents(&notes, &finder, MATCH_CAP, &|| !live(), &mut |batch| {
        if !live() {
            return;
        }
        let _ = reports.send(Report::Content {
            generation: job.generation,
            hits: batch.hits,
            done: batch.done,
            complete: batch.complete && !walk.truncated,
        });
        on_result();
    });
}

fn filename_hits(notes: &[NoteFile], finder: &Finder) -> Vec<NameHit> {
    notes
        .iter()
        .filter(|note| name_matches(finder, note))
        .map(|note| NameHit {
            path: note.path.clone(),
            relative: note.relative.clone(),
        })
        .collect()
}

fn name_matches(finder: &Finder, note: &NoteFile) -> bool {
    if text_matches(finder, &note.name) {
        return true;
    }
    note.relative != note.name && text_matches(finder, &note.relative)
}

fn text_matches(finder: &Finder, text: &str) -> bool {
    let doc = Document::from_text(text);
    finder.next(doc.rope(), 0).is_some()
}

struct ContentBatch {
    hits: Vec<ContentHit>,
    done: bool,
    complete: bool,
}

/// `None` when `stopped` fires. Each file that has matches is one batch, and
/// the last batch has `done` set, so the list can grow while the walk continues.
fn scan_contents(
    notes: &[NoteFile],
    finder: &Finder,
    limit: usize,
    stopped: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(ContentBatch),
) -> Option<()> {
    let mut total = 0usize;
    let mut complete = true;
    for note in notes {
        if stopped() {
            return None;
        }
        let room = limit.saturating_sub(total);
        if room == 0 {
            complete = false;
            break;
        }
        let Some(doc) = read_note(&note.path) else {
            continue;
        };
        let found = finder.first_matches(doc.rope(), room + 1);
        let extra = found.len() > room;
        let mut hits = Vec::new();
        for range in found.into_iter().take(room) {
            let preview = preview(&doc, &range);
            let text = capped_match_text(&doc, &range);
            hits.push(ContentHit {
                path: note.path.clone(),
                relative: note.relative.clone(),
                range,
                text,
                preview,
            });
        }
        total += hits.len();
        if extra {
            emit(ContentBatch {
                hits,
                done: true,
                complete: false,
            });
            return Some(());
        }
        if !hits.is_empty() {
            emit(ContentBatch {
                hits,
                done: false,
                complete: true,
            });
        }
    }
    emit(ContentBatch {
        hits: Vec::new(),
        done: true,
        complete,
    });
    Some(())
}

/// `None` when `stopped` fires, so a replaced query does not publish a partial list.
#[cfg(test)]
fn content_hits(
    notes: &[NoteFile],
    finder: &Finder,
    limit: usize,
    stopped: &dyn Fn() -> bool,
) -> Option<ContentList> {
    let mut list = ContentList {
        hits: Vec::new(),
        complete: true,
    };
    scan_contents(notes, finder, limit, stopped, &mut |batch| {
        list.hits.extend(batch.hits);
        if batch.done {
            list.complete = batch.complete;
        }
    })?;
    Some(list)
}

fn read_note(path: &Path) -> Option<Document> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    Document::open(path).ok()
}

fn capped_match_text(doc: &Document, range: &Range<usize>) -> String {
    let end = range.end.min(doc.len());
    let start = range.start.min(end);
    let capped_end = if end - start > MAX_HIT_TEXT_BYTES {
        doc.floor_char_boundary(start.saturating_add(MAX_HIT_TEXT_BYTES))
            .max(start)
    } else {
        end
    };
    if !doc.is_char_boundary(start) || !doc.is_char_boundary(capped_end) {
        return String::new();
    }
    doc.slice(start..capped_end).into_owned()
}

fn preview(doc: &Document, range: &Range<usize>) -> String {
    let rope = doc.rope();
    let at = range.start.min(rope.len_bytes());
    let line = rope.byte_to_line(at);
    let line_start = rope.line_to_char(line);
    let line_end = if line + 1 < rope.len_lines() {
        rope.line_to_char(line + 1)
            .saturating_sub(1)
            .max(line_start)
    } else {
        rope.len_chars()
    };
    let count = line_end - line_start;
    if count <= PREVIEW_MAX_CHARS {
        let slice: Cow<'_, str> = rope.slice(line_start..line_end).into();
        return slice.trim().to_string();
    }
    let local = rope.byte_to_char(at).clamp(line_start, line_end) - line_start;
    let from = local.saturating_sub(PREVIEW_MAX_CHARS / 2);
    let to = (from + PREVIEW_MAX_CHARS).min(count);
    let window: Cow<'_, str> = rope.slice(line_start + from..line_start + to).into();
    let snippet = window.trim();
    let mut out = String::with_capacity(snippet.len() + 6);
    if from > 0 {
        out.push('…');
    }
    out.push_str(snippet);
    if to < count {
        out.push('…');
    }
    out
}

fn content_label(hit: &ContentHit) -> String {
    if hit.preview.is_empty() {
        hit.relative.clone()
    } else {
        format!("{}  {}", hit.relative, hit.preview)
    }
}

fn fit_label(
    ui: &egui::Ui,
    text: String,
    font: FontId,
    color: egui::Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text,
        egui::TextFormat {
            font_id: font,
            color,
            ..Default::default()
        },
    );
    job.wrap.max_width = max_width.max(0.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    ui.painter().layout_job(job)
}

/// A click outside a focused field surrenders focus before the field
/// reads this frame's text. Hold focus through the edit, then surrender,
/// so a query and a click in the same frame see the new text.
fn show_field(ui: &mut egui::Ui, edit: TextEdit<'_>) -> egui::text_edit::TextEditOutput {
    let prev = ui
        .ctx()
        .options(|options| options.input_options.surrender_focus_on);
    ui.ctx().options_mut(|options| {
        options.input_options.surrender_focus_on = egui::SurrenderFocusOn::Never;
    });
    let output = edit.show(ui);
    ui.ctx().options_mut(|options| {
        options.input_options.surrender_focus_on = prev;
    });
    let clicked_outside = ui.input(|input| input.pointer.any_click()) && !output.response.hovered();
    if clicked_outside && ui.memory(|memory| memory.has_focus(output.response.id)) {
        ui.memory_mut(|memory| memory.surrender_focus(output.response.id));
    }
    output
}

fn select_all(
    edit: &egui::text_edit::TextEditOutput,
    ctx: &egui::Context,
    id: egui::Id,
    chars: usize,
) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = edit.state.clone();
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(0),
        CCursor::new(chars),
    )));
    state.store(ctx, id);
}

struct Shape {
    names_done: bool,
    content_done: bool,
    content_complete: bool,
    names: usize,
    contents: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Searching,
    NoMatches,
    FilesHeader,
    NoFileNames,
    Hit(usize),
    InFilesHeader,
    SearchingContents,
    NoContentMatches,
    MoreNotListed,
}

struct ListLayout {
    count: usize,
    banner: Option<Slot>,
    no_names_at: Option<usize>,
    names_at: Option<usize>,
    name_count: usize,
    in_files_at: Option<usize>,
    searching_at: Option<usize>,
    contents_at: Option<usize>,
    content_count: usize,
    no_content_at: Option<usize>,
    more_at: Option<usize>,
    still_at: Option<usize>,
}

fn list_layout(shape: &Shape) -> ListLayout {
    if !shape.names_done && shape.names == 0 {
        return ListLayout {
            count: 1,
            banner: Some(Slot::Searching),
            ..ListLayout::empty()
        };
    }
    if shape.names_done && shape.content_done && shape.names == 0 && shape.contents == 0 {
        return ListLayout {
            count: 1,
            banner: Some(Slot::NoMatches),
            ..ListLayout::empty()
        };
    }
    let mut count = 1;
    let (names_at, no_names_at) = if shape.names == 0 {
        let at = count;
        count += 1;
        (None, Some(at))
    } else {
        let at = count;
        count += shape.names;
        (Some(at), None)
    };
    let mut in_files_at = None;
    let mut searching_at = None;
    let mut contents_at = None;
    let mut no_content_at = None;
    let mut more_at = None;
    let mut still_at = None;
    if shape.names_done {
        in_files_at = Some(count);
        count += 1;
        if !shape.content_done && shape.contents == 0 {
            searching_at = Some(count);
            count += 1;
        }
        if shape.contents > 0 {
            contents_at = Some(count);
            count += shape.contents;
        }
        if shape.content_done && shape.contents == 0 {
            no_content_at = Some(count);
            count += 1;
        }
        if shape.content_done && !shape.content_complete {
            more_at = Some(count);
            count += 1;
        }
        if !shape.content_done && shape.contents > 0 {
            still_at = Some(count);
            count += 1;
        }
    }
    ListLayout {
        count,
        banner: None,
        no_names_at,
        names_at,
        name_count: shape.names,
        in_files_at,
        searching_at,
        contents_at,
        content_count: shape.contents,
        no_content_at,
        more_at,
        still_at,
    }
}

impl ListLayout {
    fn empty() -> Self {
        Self {
            count: 0,
            banner: None,
            no_names_at: None,
            names_at: None,
            name_count: 0,
            in_files_at: None,
            searching_at: None,
            contents_at: None,
            content_count: 0,
            no_content_at: None,
            more_at: None,
            still_at: None,
        }
    }
}

fn slot_at(layout: &ListLayout, index: usize) -> Option<Slot> {
    if index >= layout.count {
        return None;
    }
    if let Some(slot) = layout.banner {
        return Some(slot);
    }
    if index == 0 {
        return Some(Slot::FilesHeader);
    }
    if layout.no_names_at == Some(index) {
        return Some(Slot::NoFileNames);
    }
    if let Some(at) = layout.names_at
        && index >= at
        && index < at + layout.name_count
    {
        return Some(Slot::Hit(index - at));
    }
    if layout.in_files_at == Some(index) {
        return Some(Slot::InFilesHeader);
    }
    if layout.searching_at == Some(index) || layout.still_at == Some(index) {
        return Some(Slot::SearchingContents);
    }
    if let Some(at) = layout.contents_at
        && index >= at
        && index < at + layout.content_count
    {
        return Some(Slot::Hit(layout.name_count + (index - at)));
    }
    if layout.no_content_at == Some(index) {
        return Some(Slot::NoContentMatches);
    }
    if layout.more_at == Some(index) {
        return Some(Slot::MoreNotListed);
    }
    None
}

fn hit_row(layout: &ListLayout, hit: usize) -> Option<usize> {
    if hit < layout.name_count {
        return layout.names_at.map(|at| at + hit);
    }
    let content = hit - layout.name_count;
    if content < layout.content_count {
        layout.contents_at.map(|at| at + content)
    } else {
        None
    }
}

fn rope_starts_with(rope: &Rope, range: Range<usize>, prefix: &str) -> bool {
    if range.len() < prefix.len() {
        return false;
    }
    let mut rest = prefix.as_bytes();
    for chunk in rope.byte_slice(range).chunks() {
        let n = chunk.len().min(rest.len());
        if chunk.as_bytes()[..n] != rest[..n] {
            return false;
        }
        rest = &rest[n..];
        if rest.is_empty() {
            return true;
        }
    }
    rest.is_empty()
}

fn candidate_matches_hit(
    doc: &Document,
    candidate: &Range<usize>,
    expected_len: usize,
    text: &str,
    truncated: bool,
) -> bool {
    let target_len = if truncated { expected_len } else { text.len() };
    candidate.len() == target_len && rope_starts_with(doc.rope(), candidate.clone(), text)
}

fn locate_match(
    doc: &Document,
    finder: &Finder,
    range: Range<usize>,
    text: &str,
) -> Option<Range<usize>> {
    let expected_len = range.len();
    let truncated =
        !text.is_empty() && expected_len > MAX_HIT_TEXT_BYTES && text.len() < expected_len;
    if range.end <= doc.len()
        && range.start <= range.end
        && doc.is_char_boundary(range.start)
        && doc.is_char_boundary(range.end)
        && candidate_matches_hit(doc, &range, expected_len, text, truncated)
        && finder.next(doc.rope(), range.start).as_ref() == Some(&range)
    {
        return Some(range);
    }
    let mut best: Option<Range<usize>> = None;
    let mut best_dist = usize::MAX;
    for candidate in finder.first_matches(doc.rope(), MATCH_CAP) {
        if !candidate_matches_hit(doc, &candidate, expected_len, text, truncated) {
            continue;
        }
        let dist = candidate.start.abs_diff(range.start);
        if dist < best_dist {
            best_dist = dist;
            best = Some(candidate);
        }
    }
    best
}

/// Smallest offset that puts `[row_y, row_y + ROW_H]` inside the window.
/// `None` when that row is already fully visible.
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use inkmark_files::walk_notes;

    use super::*;

    fn options(case_sensitive: bool) -> SearchOptions {
        SearchOptions {
            case_sensitive,
            regex: false,
        }
    }

    #[test]
    fn a_name_matches_the_file_name_or_its_path() {
        let notes = vec![NoteFile {
            name: "Yeast.md".into(),
            relative: "recipes/Yeast.md".into(),
            path: PathBuf::from("recipes/Yeast.md"),
        }];
        let finder = Finder::compile("yeast", options(false)).unwrap();
        assert_eq!(filename_hits(&notes, &finder).len(), 1);
        let finder = Finder::compile("recipes/yeast", options(false)).unwrap();
        assert_eq!(
            filename_hits(&notes, &finder)[0].relative,
            "recipes/Yeast.md"
        );
        let finder = Finder::compile("yeast", options(true)).unwrap();
        assert!(filename_hits(&notes, &finder).is_empty());
    }

    #[test]
    fn a_crlf_file_is_searched_in_document_bytes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("note.md"), b"a\r\nb\r\n").unwrap();
        let notes = walk_notes(dir.path(), false, None).unwrap();
        let finder = Finder::compile("b", options(true)).unwrap();
        let found = content_hits(&notes, &finder, 10, &|| false).unwrap();
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].range, 2..3);
        assert_eq!(found.hits[0].text, "b");
        assert_eq!(found.hits[0].preview, "b");
        assert!(found.complete);
    }

    #[test]
    fn content_hits_keep_the_first_matches_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("n.md"), "a a a a\n").unwrap();
        let notes = walk_notes(dir.path(), false, None).unwrap();
        let finder = Finder::compile("a", options(true)).unwrap();
        let found = content_hits(&notes, &finder, 2, &|| false).unwrap();
        assert_eq!(found.hits.len(), 2);
        assert!(!found.complete);
        assert!(content_hits(&notes, &finder, 10, &|| true).is_none());
    }

    #[test]
    fn content_matches_are_reported_as_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.md"), "token\n").unwrap();
        fs::write(dir.path().join("b.md"), "token\n").unwrap();
        let notes = walk_notes(dir.path(), false, None).unwrap();
        let finder = Finder::compile("token", options(true)).unwrap();
        let mut batches = 0;
        let mut total = 0;
        let mut finished = false;
        scan_contents(&notes, &finder, 10, &|| false, &mut |batch| {
            if !batch.hits.is_empty() {
                batches += 1;
                total += batch.hits.len();
            }
            if batch.done {
                finished = true;
                assert!(batch.complete);
            }
        })
        .unwrap();
        assert!(batches >= 2);
        assert_eq!(total, 2);
        assert!(finished);
    }

    #[test]
    fn a_moved_match_keeps_its_text_and_a_missing_one_is_dropped() {
        let finder = Finder::compile("token", options(true)).unwrap();
        let same = Document::from_text("see token here\n");
        assert_eq!(locate_match(&same, &finder, 4..9, "token"), Some(4..9));

        let moved = Document::from_text("xxsee token here\n");
        assert_eq!(locate_match(&moved, &finder, 4..9, "token"), Some(6..11));

        let gone = Document::from_text("see nothing here\n");
        assert_eq!(locate_match(&gone, &finder, 4..9, "token"), None);
    }

    #[test]
    fn a_visible_row_stays_and_a_hidden_row_scrolls_to_its_edge() {
        assert_eq!(offset_to_reveal(0.0, 0.0, 100.0), None);
        assert_eq!(offset_to_reveal(22.0, 0.0, 100.0), None);
        assert_eq!(offset_to_reveal(220.0, 0.0, 100.0), Some(142.0));
        assert_eq!(offset_to_reveal(0.0, 50.0, 100.0), Some(0.0));
    }

    fn slots(shape: &Shape) -> Vec<Slot> {
        let layout = list_layout(shape);
        (0..layout.count)
            .map(|index| slot_at(&layout, index).unwrap())
            .collect()
    }

    #[test]
    fn result_rows_follow_the_section_order() {
        assert_eq!(
            slots(&Shape {
                names_done: false,
                content_done: false,
                content_complete: true,
                names: 0,
                contents: 0,
            }),
            vec![Slot::Searching]
        );
        assert_eq!(
            slots(&Shape {
                names_done: true,
                content_done: true,
                content_complete: true,
                names: 0,
                contents: 0,
            }),
            vec![Slot::NoMatches]
        );
        assert_eq!(
            slots(&Shape {
                names_done: true,
                content_done: false,
                content_complete: true,
                names: 1,
                contents: 1,
            }),
            vec![
                Slot::FilesHeader,
                Slot::Hit(0),
                Slot::InFilesHeader,
                Slot::Hit(1),
                Slot::SearchingContents,
            ]
        );
        let done = Shape {
            names_done: true,
            content_done: true,
            content_complete: false,
            names: 0,
            contents: 2,
        };
        assert_eq!(
            slots(&done),
            vec![
                Slot::FilesHeader,
                Slot::NoFileNames,
                Slot::InFilesHeader,
                Slot::Hit(0),
                Slot::Hit(1),
                Slot::MoreNotListed,
            ]
        );
        let layout = list_layout(&done);
        assert_eq!(hit_row(&layout, 0), Some(3));
        assert_eq!(hit_row(&layout, 1), Some(4));
        assert_eq!(hit_row(&layout, 2), None);
    }

    #[test]
    fn locate_match_handles_stale_mid_utf8_range() {
        // After a multi-byte edit, a stale match range may fall inside a UTF-8 char.
        let doc = Document::from_text("éé needle\n");
        let finder = Finder::compile("needle", options(false)).unwrap();
        // Bytes 1..7 land mid-character inside both 2-byte 'é's.
        assert!(!doc.is_char_boundary(1));
        assert_eq!(locate_match(&doc, &finder, 1..7, "needle"), Some(5..11));
        assert_eq!(locate_match(&doc, &finder, 1..3, "missing"), None);
    }

    #[test]
    fn preview_handles_short_and_long_lines_at_start_middle_and_end() {
        assert_eq!(preview(&Document::from_text(""), &(0..0)), "");
        assert_eq!(
            preview(&Document::from_text("  hello world  \n"), &(2..7)),
            "hello world"
        );

        let exact = "x".repeat(PREVIEW_MAX_CHARS);
        let exact_doc = Document::from_text(&exact);
        assert_eq!(preview(&exact_doc, &(0..1)), exact);

        let one_over: String = (0..=PREVIEW_MAX_CHARS)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let one_over_doc = Document::from_text(&one_over);
        assert_eq!(
            preview(&one_over_doc, &(0..1)),
            format!("{}…", &one_over[..PREVIEW_MAX_CHARS])
        );
        assert_eq!(
            preview(
                &one_over_doc,
                &(PREVIEW_MAX_CHARS / 2..PREVIEW_MAX_CHARS / 2 + 1)
            ),
            format!("{}…", &one_over[..PREVIEW_MAX_CHARS])
        );
        assert_eq!(
            preview(
                &one_over_doc,
                &(PREVIEW_MAX_CHARS / 2 + 1..PREVIEW_MAX_CHARS / 2 + 2)
            ),
            format!("…{}", &one_over[1..=PREVIEW_MAX_CHARS])
        );

        let pad = "p".repeat(100_000);
        let huge_line = format!("START{pad}MIDDLE{pad}END\n");
        let huge_doc = Document::from_text(&huge_line);

        let at_start = preview(&huge_doc, &(0..5));
        assert!(at_start.starts_with("START"));
        assert!(!at_start.starts_with('…'));
        assert!(at_start.ends_with('…'));
        assert_eq!(at_start.chars().count(), PREVIEW_MAX_CHARS + 1);

        let mid_pos = huge_line.find("MIDDLE").unwrap();
        let at_mid = preview(&huge_doc, &(mid_pos..mid_pos + 6));
        assert!(at_mid.starts_with('…'));
        assert!(at_mid.ends_with('…'));
        assert!(at_mid.contains("MIDDLE"));
        assert_eq!(at_mid.chars().count(), PREVIEW_MAX_CHARS + 2);

        let end_pos = huge_line.find("END").unwrap();
        let at_end = preview(&huge_doc, &(end_pos..end_pos + 3));
        assert!(at_end.starts_with('…'));
        assert!(!at_end.ends_with('…'));
        assert!(at_end.ends_with("END"));

        let nl_pos = huge_line.len() - 1;
        let at_nl = preview(&huge_doc, &(nl_pos..nl_pos + 1));
        assert!(at_nl.starts_with('…'));
        assert!(!at_nl.ends_with('…'));
        assert!(at_nl.ends_with("END"));
    }

    #[test]
    fn preview_respects_multibyte_unicode_boundaries() {
        let left = "é漢🎉".repeat(30); // 90 chars
        let right = "🎉漢é".repeat(30); // 90 chars
        let line = format!("{left}🎯{right}\n");
        let doc = Document::from_text(&line);
        let target = line.find('🎯').unwrap();

        let start = preview(&doc, &(0..2));
        assert!(!start.starts_with('…'));
        assert!(start.ends_with('…'));
        assert_eq!(start.chars().count(), PREVIEW_MAX_CHARS + 1);

        let mid = preview(&doc, &(target..target + '🎯'.len_utf8()));
        assert!(mid.starts_with('…'));
        assert!(mid.ends_with('…'));
        assert!(mid.contains('🎯'));
        assert_eq!(mid.chars().count(), PREVIEW_MAX_CHARS + 2);

        let tail_start = line.len() - 1 - 'é'.len_utf8();
        let end = preview(&doc, &(tail_start..line.len() - 1));
        assert!(end.starts_with('…'));
        assert!(!end.ends_with('…'));
        assert!(end.ends_with('é'));

        // Mid-UTF-8 synthetic offset must not panic.
        assert!(!doc.is_char_boundary(1));
        let mid_char = preview(&doc, &(1..2));
        assert!(!mid_char.starts_with('…'));
        assert!(mid_char.ends_with('…'));
    }

    #[test]
    fn preview_and_hit_text_handle_multiline_and_huge_matches() {
        let dir = tempfile::tempdir().unwrap();
        let multiline_body = format!("BEGIN {}\nsecond line\nthird line END\n", "m".repeat(120));
        let emoji_body = format!("a{}", "🎉".repeat(200)); // 1 + 800 bytes; cap 256 falls mid-emoji
        let exact_body = "z".repeat(MAX_HIT_TEXT_BYTES);

        fs::write(dir.path().join("multi.md"), &multiline_body).unwrap();
        fs::write(dir.path().join("emoji.md"), &emoji_body).unwrap();
        fs::write(dir.path().join("exact.md"), &exact_body).unwrap();

        let notes = walk_notes(dir.path(), false, None).unwrap();
        let regex_opts = SearchOptions {
            case_sensitive: true,
            regex: true,
        };

        let multi_finder = Finder::compile(r"(?s)BEGIN.*END", regex_opts).unwrap();
        let multi = content_hits(&notes, &multi_finder, 10, &|| false).unwrap();
        assert_eq!(multi.hits.len(), 1);
        let hit = &multi.hits[0];
        assert!(!hit.preview.contains('\n'));
        assert!(hit.preview.starts_with("BEGIN"));
        assert!(hit.preview.ends_with('…'));
        assert_eq!(hit.preview.chars().count(), PREVIEW_MAX_CHARS + 1);
        assert_eq!(hit.range.len(), multiline_body.len() - 1);
        assert!(hit.text.len() <= MAX_HIT_TEXT_BYTES);

        let all_finder = Finder::compile(r"(?s).+", regex_opts).unwrap();
        let emoji_notes: Vec<_> = notes
            .iter()
            .filter(|n| n.name == "emoji.md")
            .cloned()
            .collect();
        let emoji = content_hits(&emoji_notes, &all_finder, 10, &|| false).unwrap();
        assert_eq!(emoji.hits.len(), 1);
        let hit = &emoji.hits[0];
        assert_eq!(hit.range, 0..emoji_body.len());
        // 1 byte 'a' + 63 four-byte emoji = 253 bytes (floored before the 64th emoji at 253..257).
        assert_eq!(hit.text.len(), 253);
        assert!(emoji_body.starts_with(&hit.text));

        let exact_notes: Vec<_> = notes
            .iter()
            .filter(|n| n.name == "exact.md")
            .cloned()
            .collect();
        let exact = content_hits(&exact_notes, &all_finder, 10, &|| false).unwrap();
        assert_eq!(exact.hits.len(), 1);
        assert_eq!(exact.hits[0].text.len(), MAX_HIT_TEXT_BYTES);
        assert_eq!(exact.hits[0].text, exact_body);
    }

    #[test]
    fn locate_match_works_with_truncated_huge_match_text() {
        let dir = tempfile::tempdir().unwrap();
        let payload = format!("BEGIN-{}-END", "🎉x".repeat(400)); // > 2000 bytes, spans rope chunks
        let original = format!("header\n{payload}\ntrailer\n");
        fs::write(dir.path().join("big.md"), &original).unwrap();

        let notes = walk_notes(dir.path(), false, None).unwrap();
        let finder = Finder::compile(
            r"(?s)BEGIN-.*?-END",
            SearchOptions {
                case_sensitive: true,
                regex: true,
            },
        )
        .unwrap();
        let found = content_hits(&notes, &finder, 10, &|| false).unwrap();
        assert_eq!(found.hits.len(), 1);
        let hit = &found.hits[0];
        assert!(hit.text.len() <= MAX_HIT_TEXT_BYTES);
        assert!(hit.text.len() < hit.range.len());

        // Unchanged document locates the full original range.
        let doc = Document::from_text(&original);
        assert_eq!(
            locate_match(&doc, &finder, hit.range.clone(), &hit.text),
            Some(hit.range.clone())
        );

        // Inserted text before the match shifts it; locate_match finds the shifted full range.
        let prefix = "inserted line\n";
        let moved = Document::from_text(&format!("{prefix}{original}"));
        let expected_moved = (hit.range.start + prefix.len())..(hit.range.end + prefix.len());
        assert_eq!(
            locate_match(&moved, &finder, hit.range.clone(), &hit.text),
            Some(expected_moved)
        );

        // Length change inside the huge match drops it instead of selecting a different span.
        let shortened = Document::from_text(&original.replacen("🎉x", "🎉", 1));
        assert_eq!(
            locate_match(&shortened, &finder, hit.range.clone(), &hit.text),
            None
        );

        // Prefix change of identical length also drops it.
        let reworded = Document::from_text(&original.replacen("BEGIN-🎉", "BEGIN-Z", 1));
        assert_eq!(
            locate_match(&reworded, &finder, hit.range.clone(), &hit.text),
            None
        );

        // Distinguishes a truncated match from a shorter match with the same prefix.
        let shared = "a".repeat(MAX_HIT_TEXT_BYTES);
        let two = Document::from_text(&format!("{shared}\n{shared}bbbb\n"));
        let word_finder = Finder::compile(
            r"a+b*",
            SearchOptions {
                case_sensitive: true,
                regex: true,
            },
        )
        .unwrap();
        let short_range = 0..MAX_HIT_TEXT_BYTES;
        let long_start = MAX_HIT_TEXT_BYTES + 1;
        let long_range = long_start..(long_start + MAX_HIT_TEXT_BYTES + 4);
        assert_eq!(
            locate_match(&two, &word_finder, short_range.clone(), &shared),
            Some(short_range)
        );
        assert_eq!(
            locate_match(&two, &word_finder, long_range.clone(), &shared),
            Some(long_range)
        );
    }

    #[test]
    fn preview_and_capped_text_handle_edge_ranges() {
        let doc = Document::from_text("hello\n");
        assert_eq!(preview(&doc, &(6..6)), "");
        assert_eq!(preview(&doc, &(999..1200)), "");
        assert_eq!(capped_match_text(&doc, &(999..1200)), "");

        let utf8 = Document::from_text("éé");
        assert!(!utf8.is_char_boundary(1));
        assert_eq!(capped_match_text(&utf8, &(1..3)), "");
    }
}

/// Folder search on the generated 10,000-note folder. Run with
/// `cargo test --release -p inkmark -- --ignored --nocapture bench_folder_search`,
/// or through `scripts/bench.sh`.
#[cfg(test)]
mod bench {
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;
    use std::time::Instant;

    use inkmark_bench::{Reporter, fixtures};

    use super::*;

    #[test]
    #[ignore]
    fn bench_folder_search_10k() {
        let root = fixtures::dir().join("folder-10k");
        if !root.exists() {
            let notes = if inkmark_bench::quick() {
                2_000
            } else {
                10_000
            };
            fixtures::write_folder(&root, notes, fixtures::SEED).unwrap();
        }
        let reporter = Reporter::new("search");
        for (name, query, regex) in [
            ("folder_rare_word", fixtures::NEEDLE, false),
            ("folder_common_word", "the", false),
            ("folder_regex", r"\b\w+ly\b", true),
        ] {
            let (mut names, mut first, mut done) = (Vec::new(), Vec::new(), Vec::new());
            let mut hits = 0;
            for _ in 0..inkmark_bench::iterations(5, 2) {
                let job = Job {
                    generation: 1,
                    root: root.clone(),
                    query: query.into(),
                    case_sensitive: false,
                    regex,
                    show_all: false,
                };
                let cancel = AtomicU64::new(1);
                let (tx, rx) = mpsc::channel();
                let started = Instant::now();
                let ms = |t: Instant| t.duration_since(started).as_secs_f64() * 1000.0;
                let stamps = std::cell::RefCell::new(Vec::new());
                run_job(&job, &cancel, &tx, &|| {
                    stamps.borrow_mut().push(Instant::now())
                });
                drop(tx);
                let stamps = stamps.into_inner();
                let mut first_content = None;
                hits = 0;
                for (report, at) in rx.iter().zip(&stamps) {
                    match report {
                        Report::Names { .. } => names.push(ms(*at)),
                        Report::Content {
                            hits: h, done: d, ..
                        } => {
                            hits += h.len();
                            if !h.is_empty() && first_content.is_none() {
                                first_content = Some(ms(*at));
                            }
                            if d {
                                done.push(ms(*at));
                            }
                        }
                        Report::Failed { message, .. } => panic!("{message}"),
                    }
                }
                first.extend(first_content);
            }
            reporter.record(&format!("{name}_names"), &names, None, &[]);
            reporter.record(&format!("{name}_first_content"), &first, None, &[]);
            reporter.record(
                &format!("{name}_done"),
                &done,
                None,
                &[("hits", hits as f64)],
            );
        }
    }
}
