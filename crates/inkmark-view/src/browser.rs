//! The folder sidebar: a virtualized tree over [`inkmark_files::Tree`].
//! Directory listings run on a worker thread; a frame only paints the rows
//! in view. Expanded folders are watched, so a create, rename or delete
//! shows up without Refresh.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use egui::{
    Align2, EventFilter, FontId, Id, Key, Modifiers, Rect, Response, RichText, ScrollArea, Sense,
    Ui, pos2, vec2,
};
use inkmark_files::{Entry, Kind, Pending, Row, Tree, Watch, is_visible_dot_dir, list_dir};

use crate::keys::{self, Action};
use crate::theme::{self, Theme};

const ROW_H: f32 = 22.0;
/// Cooldown before retrying `Watch::new` after a transient OS watch limit error.
const WATCH_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// A file the sidebar asked to open. `pin` is a double click; a single
/// click or Enter leaves it false so the app can use the preview tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenFile {
    pub path: PathBuf,
    pub pin: bool,
}

#[derive(Default)]
pub struct BrowserOutput {
    /// A Markdown file the user asked to open. The app focuses that file's
    /// tab, or opens a new one.
    pub open_file: Option<OpenFile>,
    /// The Open Folder… button. The app shows the portal folder picker.
    pub open_folder: bool,
    /// New file, in the selected folder or the root.
    pub new_file: bool,
    /// New folder, in the selected folder or the root.
    pub new_folder: bool,
    /// Search the open folder. The app opens the same bar as Ctrl+Shift+F.
    pub search: bool,
    /// Rename… (F2 or the context menu). The app asks for the new name.
    pub rename: Option<PathBuf>,
    /// Move to Trash (Delete or the context menu). The app confirms first.
    pub trash: Option<PathBuf>,
    /// Move to… The app shows the portal folder picker.
    pub move_to: Option<PathBuf>,
    /// A row dropped onto a folder: (what, into which folder).
    pub dropped: Option<(PathBuf, PathBuf)>,
}

/// A row being dragged, as egui's drag-and-drop payload.
struct Dragged(PathBuf);

/// A context-menu choice, applied after the rows are drawn.
enum MenuAction {
    Rename(PathBuf),
    MoveTo(PathBuf),
    Trash(PathBuf),
    NewFileIn(PathBuf),
    NewFolderIn(PathBuf),
}

struct Listed {
    ticket: u64,
    index: usize,
    generation: u64,
    result: io::Result<Vec<Entry>>,
}

enum Job {
    List(Pending, u64),
    Stop,
}

enum WatchState {
    Uninit,
    Active(Watch),
    /// Watcher creation failed at this instant; retried on `set_root`,
    /// `refresh`, or after `WATCH_RETRY_BACKOFF`.
    Unavailable(Instant),
}

/// Shared immutable row-painting state borrowed beside cached rows in `rows_ui`.
struct RowView<'a> {
    selected: &'a Option<PathBuf>,
    current: &'a Option<PathBuf>,
    dirty: &'a HashSet<PathBuf>,
    changed: &'a HashSet<PathBuf>,
    missing: &'a HashSet<PathBuf>,
    theme: &'a Theme,
}

pub struct FileBrowser {
    tree: Tree,
    tx: Sender<Job>,
    rx: Receiver<Listed>,
    /// Bumped when the root changes so a listing already in flight is dropped.
    epoch: Arc<AtomicU64>,
    ticket: u64,
    inflight: HashSet<(usize, u64)>,
    /// Tree revision last scanned for pending directory listings.
    pending_checked_revision: u64,
    selected: Option<PathBuf>,
    current: Option<PathBuf>,
    /// Open documents with unsaved edits. Every one of those rows is marked,
    /// not only the file on screen.
    dirty: HashSet<PathBuf>,
    /// Open files another program changed. Those rows show ↻.
    changed: HashSet<PathBuf>,
    /// Open files that are gone from disk. Those rows show ✕.
    missing: HashSet<PathBuf>,
    /// Cached merge of `tree.rows()` with `missing` when `missing` is non-empty.
    merged_rows: Vec<Row>,
    merged_revision: u64,
    missing_dirty: bool,
    focus_next: bool,
    /// The open file was scrolled into view for the current path.
    revealed: bool,
    id: Id,
    painted: usize,
    scroll_to: Option<f32>,
    row_rects: HashMap<PathBuf, Rect>,
    up_rect: Option<Rect>,
    open_folder_rect: Option<Rect>,
    refresh_rect: Option<Rect>,
    new_file_rect: Option<Rect>,
    new_folder_rect: Option<Rect>,
    search_rect: Option<Rect>,
    /// A folder just created here, scrolled into view once its row is listed.
    /// Cleared when the row appears, or when a finished listing shows it will
    /// not. A hidden name is never stored here.
    reveal_path: Option<PathBuf>,
    watch: WatchState,
    /// Tree revision last synced to `watch`.
    watch_synced_revision: u64,
    /// The context the sidebar was last drawn in, so a change made between
    /// frames (the app opening a folder or creating a file) can ask for
    /// the frame that lists it. There is no timer to fall back on.
    ctx: Option<egui::Context>,
    /// Colors, refreshed from the context every frame.
    theme: std::sync::Arc<Theme>,
    /// Shortcuts, shared with the editor panes and the app shell.
    keys: keys::KeyMap,
    /// The last primary click on a row: its path, and the `Ui` input time.
    /// The next primary click on that same path, inside the double-click
    /// window, pins. A middle click does not update this. egui's own count
    /// is global to the pointer, so another row or another button inside
    /// the window would otherwise count as a double or a triple.
    last_primary_click: Option<(PathBuf, f64)>,
}

impl FileBrowser {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let (tx, rx, epoch) = spawn_lister();
        Self {
            tree: Tree::new(root),
            tx,
            rx,
            epoch,
            ticket: 1,
            inflight: HashSet::new(),
            pending_checked_revision: 0,
            selected: None,
            current: None,
            dirty: HashSet::new(),
            changed: HashSet::new(),
            missing: HashSet::new(),
            merged_rows: Vec::new(),
            merged_revision: 0,
            missing_dirty: false,
            focus_next: false,
            revealed: false,
            id: Id::unique("file_browser"),
            painted: 0,
            scroll_to: None,
            row_rects: HashMap::new(),
            up_rect: None,
            open_folder_rect: None,
            refresh_rect: None,
            new_file_rect: None,
            new_folder_rect: None,
            search_rect: None,
            reveal_path: None,
            watch: WatchState::Uninit,
            watch_synced_revision: 0,
            ctx: None,
            theme: std::sync::Arc::new(Theme::dark()),
            keys: keys::KeyMap::builtin(),
            last_primary_click: None,
        }
    }

    /// Replaces the shortcuts. The app does this when config.toml changes.
    pub fn set_keys(&mut self, keys: keys::KeyMap) {
        self.keys = keys;
    }

    pub fn root(&self) -> &Path {
        self.tree.root()
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    /// The sidebar's "All files" toggle. A folder search uses the same filter.
    pub fn show_all(&self) -> bool {
        self.tree.show_all()
    }

    pub fn set_root(&mut self, root: PathBuf) {
        self.tree.set_root(root);
        self.selected = None;
        self.scroll_to = Some(0.0);
        self.revealed = false;
        self.reveal_path = None;
        if matches!(self.watch, WatchState::Unavailable(_)) {
            self.watch = WatchState::Uninit;
        }
        self.bump_epoch();
        self.wake();
    }

    /// Asks for a frame now. The tree changed outside `show`, and nothing
    /// else may draw again for a second.
    fn wake(&self) {
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
    }

    pub fn go_up(&mut self) {
        if let Some(parent) = self.tree.parent_root() {
            self.set_root(parent);
        }
    }

    /// Which open files have unsaved edits. Each of those rows gets the ●
    /// the footer draws beside the active path.
    pub fn set_dirty(&mut self, dirty: &HashSet<PathBuf>) {
        if &self.dirty != dirty {
            self.dirty.clone_from(dirty);
            self.wake();
        }
    }

    /// Files changed on disk since they were opened or saved. Wakes only
    /// when the set changes, so a poll that finds nothing new does not
    /// repaint.
    pub fn set_changed(&mut self, changed: &HashSet<PathBuf>) {
        if &self.changed != changed {
            self.changed.clone_from(changed);
            self.wake();
        }
    }

    /// Files missing on disk. Same wake rule as [`Self::set_changed`].
    pub fn set_missing(&mut self, missing: &HashSet<PathBuf>) {
        if &self.missing != missing {
            self.missing.clone_from(missing);
            self.missing_dirty = true;
            self.wake();
        }
    }

    /// Highlights `path` and expands its parents once they are listed.
    pub fn set_current(&mut self, path: Option<PathBuf>) {
        if self.current == path {
            return;
        }
        self.current = path.clone();
        self.revealed = false;
        if let Some(path) = path {
            self.tree.reveal(&path);
            self.selected = Some(path);
        }
        self.wake();
    }

    pub fn request_focus(&mut self) {
        self.focus_next = true;
    }

    pub fn has_focus(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.has_focus(self.id))
    }

    pub fn row_count(&mut self) -> usize {
        self.rows().len()
    }

    pub fn row_names(&mut self) -> Vec<String> {
        self.rows().iter().map(|row| row.name.clone()).collect()
    }

    /// Where a row was drawn last frame, if it was in view.
    pub fn row_rect(&self, path: &Path) -> Option<Rect> {
        self.row_rects.get(path).copied()
    }

    pub fn up_rect(&self) -> Option<Rect> {
        self.up_rect
    }

    pub fn open_folder_rect(&self) -> Option<Rect> {
        self.open_folder_rect
    }

    pub fn refresh_rect(&self) -> Option<Rect> {
        self.refresh_rect
    }

    pub fn new_file_rect(&self) -> Option<Rect> {
        self.new_file_rect
    }

    pub fn new_folder_rect(&self) -> Option<Rect> {
        self.new_folder_rect
    }

    pub fn search_rect(&self) -> Option<Rect> {
        self.search_rect
    }

    /// Folder a new file would be created in: the selected folder, the
    /// parent of the selected file, or the root.
    pub fn new_file_dir(&mut self) -> PathBuf {
        let Some(path) = self.selected.clone() else {
            return self.tree.root().to_path_buf();
        };
        if let Some(row) = self.rows().iter().find(|row| row.path == path) {
            if row.kind.is_dir() {
                return row.path.clone();
            }
            if let Some(parent) = row.path.parent() {
                return parent.to_path_buf();
            }
        } else if path.is_dir() {
            return path;
        } else if let Some(parent) = path.parent() {
            return parent.to_path_buf();
        }
        self.tree.root().to_path_buf()
    }

    /// Selects `path` (e.g. after a rename), once its row is listed.
    pub fn select(&mut self, path: &Path) {
        self.selected = Some(path.to_path_buf());
        self.wake();
    }

    /// Something in `dir` was created, renamed, moved or removed by the
    /// app: re-read it now rather than waiting for the watcher.
    pub fn refresh_dir(&mut self, dir: &Path) {
        for index in self.tree.dirs_at(dir) {
            self.tree.invalidate(index);
        }
        self.wake();
    }

    /// The folder was just created here: re-read its parent. When the sidebar
    /// will list it, expand the way to it and select it once the row is
    /// listed. A name the current filter hides (a hidden dot folder while All
    /// files is off) is left unselected, so the next new file stays in the
    /// folder that was already selected.
    pub fn note_dir_created(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            self.refresh_dir(parent);
        }
        let listed = path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            self.tree.show_all() || !name.starts_with('.') || is_visible_dot_dir(&name)
        });
        if !listed {
            return;
        }
        self.tree.reveal(path);
        self.selected = Some(path.to_path_buf());
        self.reveal_path = Some(path.to_path_buf());
    }

    /// The file was just created here: re-read its folder and reveal it.
    pub fn note_created(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            let indexes = self.tree.dirs_at(parent);
            for index in indexes {
                self.tree.invalidate(index);
            }
        }
        self.set_current(Some(path.to_path_buf()));
        self.wake();
    }

    /// Rows painted last frame. A large folder stays small here.
    pub fn painted(&self) -> usize {
        self.painted
    }

    /// Picks up worker listings. `show` does this too; the app also calls it
    /// while the sidebar is hidden so a later open isn't a frame behind.
    pub fn poll_listings(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
    }

    pub fn show(&mut self, ui: &mut Ui) -> BrowserOutput {
        self.theme = theme::current(ui.ctx());
        self.poll(ui.ctx());
        if self.focus_next {
            ui.memory_mut(|m| m.request_focus(self.id));
            self.focus_next = false;
        }
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                self.id,
                EventFilter {
                    tab: false,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: false,
                },
            );
        });
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, self.theme.background);
        // Clicks on empty space focus the tree without moving the caret in a pane.
        let background = ui.interact(rect, self.id, Sense::click());
        if background.clicked() {
            background.request_focus();
        }

        let mut output = BrowserOutput::default();
        self.header(ui, &mut output);
        self.keys(ui, &mut output);
        self.rows_ui(ui, &mut output);
        // Dropped on empty space below the rows: into the root. A row
        // under the pointer has already taken the payload.
        if let Some(dragged) = background.dnd_release_payload::<Dragged>() {
            output.dropped = Some((dragged.0.clone(), self.tree.root().to_path_buf()));
        }
        // The header, keys and rows run after `poll`, so a folder they
        // expanded or a refresh they asked for has no listing in flight
        // yet. One more frame sends it; the in-flight poll then takes over.
        if self.pending_checked_revision != self.tree.revision() {
            let unsent = self
                .tree
                .pending()
                .iter()
                .any(|job| !self.inflight.contains(&(job.index, job.generation)));
            if unsent {
                ui.ctx().request_repaint();
            }
        }
        output
    }

    fn bump_epoch(&mut self) {
        self.ticket = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.inflight.clear();
        self.pending_checked_revision = 0;
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        self.poll_watch(ctx);
        while let Ok(done) = self.rx.try_recv() {
            self.inflight.remove(&(done.index, done.generation));
            if done.ticket == self.ticket {
                let interrupted = done
                    .result
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::Interrupted);
                self.tree.apply(done.index, done.generation, done.result);
                if interrupted {
                    self.pending_checked_revision = 0;
                }
            }
        }
        if self.pending_checked_revision != self.tree.revision() {
            let pending = self.tree.pending();
            for job in pending {
                if self.tree.is_loop(job.index) {
                    self.tree.mark_loop(job.index, job.generation);
                    continue;
                }
                let key = (job.index, job.generation);
                if !self.inflight.insert(key) {
                    continue;
                }
                if self.tx.send(Job::List(job, self.ticket)).is_err() {
                    self.inflight.remove(&key);
                }
            }
            self.pending_checked_revision = self.tree.revision();
        }
        if !self.inflight.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        self.reveal_if_listed();
    }

    fn poll_watch(&mut self, ctx: &egui::Context) {
        self.init_watch_with(|| {
            let ctx = ctx.clone();
            Watch::new(move || ctx.request_repaint())
        });
        let WatchState::Active(watch) = &mut self.watch else {
            return;
        };
        let rev = self.tree.revision();
        if self.watch_synced_revision != rev {
            let dirs = self.tree.expanded_dirs();
            watch.sync(&dirs);
            self.watch_synced_revision = rev;
        }
        let changed = watch.changed();
        let mut indexes = Vec::new();
        for path in &changed {
            indexes.extend(self.tree.dirs_at(path));
        }
        for index in indexes {
            self.tree.invalidate(index);
        }
        // No timer here. The watch thread requests a repaint with every
        // change, and the app repaints once a second for its disk check, so
        // a missed wake still shows within a second. A timer of its own
        // would wake an idle window several times a second (CRO-117).
    }

    fn init_watch_with(&mut self, make: impl FnOnce() -> io::Result<Watch>) {
        let should_try = match self.watch {
            WatchState::Uninit => true,
            WatchState::Unavailable(at) => at.elapsed() >= WATCH_RETRY_BACKOFF,
            WatchState::Active(_) => false,
        };
        if should_try {
            self.watch = match make() {
                Ok(watch) => {
                    self.watch_synced_revision = 0;
                    WatchState::Active(watch)
                }
                Err(_) => WatchState::Unavailable(Instant::now()),
            };
        }
    }

    fn reveal_if_listed(&mut self) {
        if !self.revealed
            && let Some(path) = self.current.clone()
            && let Some(index) = self.tree.rows().iter().position(|row| row.path == path)
        {
            self.selected = Some(path);
            self.scroll_to = Some(index as f32 * ROW_H);
            self.revealed = true;
        }
        let Some(path) = self.reveal_path.clone() else {
            return;
        };
        let listed = self.tree.rows().iter().position(|row| row.path == path);
        if let Some(index) = listed {
            self.selected = Some(path);
            self.scroll_to = Some(index as f32 * ROW_H);
            self.reveal_path = None;
            return;
        }
        // The parent was read and this folder is not in it: a delete or a
        // rename landed first. Drop the target so a later folder of the
        // same name does not take the selection.
        if self.tree.settled_without(&path) {
            self.reveal_path = None;
            if self.selected.as_deref() == Some(path.as_path()) {
                self.selected = path.parent().map(Path::to_path_buf);
            }
        }
    }

    /// `label`, plus the chord when one is bound.
    fn action_tip(&self, label: &str, action: Action) -> String {
        let chord = self.keys.shortcut_text(action);
        if chord.is_empty() {
            label.to_owned()
        } else {
            format!("{label} ({chord})")
        }
    }

    fn header(&mut self, ui: &mut Ui, output: &mut BrowserOutput) {
        let name = self.tree.root_name().to_string();
        ui.add_space(4.0);
        ui.label(RichText::new(name).strong().color(self.theme.text));
        // Marks Hack draws. Wrapped, so a narrow sidebar doesn't spill them
        // over the panes. The tooltip names the command.
        let open_tip = self.action_tip("Open folder", Action::OpenFolder);
        let new_file_tip = self.action_tip("New file", Action::NewFile);
        let new_folder_tip = self.action_tip("New folder", Action::NewFolder);
        let search_tip = self.action_tip("Search", Action::SearchFolder);
        ui.horizontal_wrapped(|ui| {
            let can_up = self.tree.parent_root().is_some();
            let up = ui
                .add_enabled(can_up, egui::Button::new("↑").small())
                .on_hover_text("Up");
            self.up_rect = Some(up.rect);
            if up.clicked() {
                self.go_up();
            }
            let open = ui
                .add(egui::Button::new("↗").small())
                .on_hover_text(open_tip);
            self.open_folder_rect = Some(open.rect);
            if open.clicked() {
                output.open_folder = true;
            }
            let refresh = ui
                .add(egui::Button::new("↻").small())
                .on_hover_text("Refresh");
            self.refresh_rect = Some(refresh.rect);
            if refresh.clicked() {
                self.refresh();
            }
            let new_file = ui
                .add(egui::Button::new("+").small())
                .on_hover_text(new_file_tip);
            self.new_file_rect = Some(new_file.rect);
            if new_file.clicked() {
                output.new_file = true;
            }
            let new_folder = ui
                .add(egui::Button::new("⊞").small())
                .on_hover_text(new_folder_tip);
            self.new_folder_rect = Some(new_folder.rect);
            if new_folder.clicked() {
                output.new_folder = true;
            }
            let search = ui
                .add(egui::Button::new("∗").small())
                .on_hover_text(search_tip);
            self.search_rect = Some(search.rect);
            if search.clicked() {
                output.search = true;
            }
            let mut show_all = self.tree.show_all();
            if ui.checkbox(&mut show_all, "All files").changed() {
                self.tree.set_show_all(show_all);
            }
        });
        ui.separator();
    }

    fn refresh(&mut self) {
        if matches!(self.watch, WatchState::Unavailable(_)) {
            self.watch = WatchState::Uninit;
        }
        let dirs = self.tree.expanded_dirs();
        let mut indexes = Vec::new();
        for path in &dirs {
            indexes.extend(self.tree.dirs_at(path));
        }
        for index in indexes {
            self.tree.invalidate(index);
        }
    }

    fn keys(&mut self, ui: &mut Ui, output: &mut BrowserOutput) {
        if !ui.memory(|m| m.has_focus(self.id)) {
            return;
        }
        // Rename and Move to Trash come from the key table, matched exactly,
        // and before the arrow keys. `consume_key` treats extra Shift as a
        // hit, so a Rename bound to ArrowUp has to be taken first or it
        // would move the selection instead.
        let actions = ui.input_mut(|input| self.keys.consume(input, keys::Scope::Browser));
        if let Some(path) = self.selected_path() {
            for action in actions {
                match action {
                    Action::Rename => output.rename = Some(path.clone()),
                    Action::MoveToTrash => output.trash = Some(path.clone()),
                    _ => {}
                }
            }
        }
        let (up, down, left, right, enter) = ui.input_mut(|input| {
            (
                input.consume_key(Modifiers::NONE, Key::ArrowUp),
                input.consume_key(Modifiers::NONE, Key::ArrowDown),
                input.consume_key(Modifiers::NONE, Key::ArrowLeft),
                input.consume_key(Modifiers::NONE, Key::ArrowRight),
                input.consume_key(Modifiers::NONE, Key::Enter),
            )
        });
        if up {
            self.move_by(-1);
        }
        if down {
            self.move_by(1);
        }
        if left {
            self.collapse_or_parent();
        }
        if right {
            self.expand_or_child();
        }
        if enter {
            self.activate(output);
        }
    }

    /// The selected row's path, if it is still listed. A missing open file
    /// stays listed after the tree drops it.
    fn selected_path(&mut self) -> Option<PathBuf> {
        let selected = self.selected.clone()?;
        self.rows()
            .iter()
            .any(|row| row.path == selected)
            .then_some(selected)
    }

    /// The folder a row dropped on `row` goes into: the row itself if it's
    /// a folder, else the folder it's in.
    fn drop_dir(row: &Row) -> Option<PathBuf> {
        if row.kind.is_dir() && !row.kind.looped() {
            Some(row.path.clone())
        } else {
            row.path.parent().map(Path::to_path_buf)
        }
    }

    /// Ensures the active row slice (`tree.cached_rows()` when `missing` is
    /// empty, `merged_rows` otherwise) is up to date.
    fn ensure_rows(&mut self) {
        let _ = self.tree.rows();
        if self.missing.is_empty() {
            if !self.merged_rows.is_empty() {
                self.merged_rows.clear();
            }
            self.missing_dirty = false;
            return;
        }
        let rev = self.tree.revision();
        if !self.missing_dirty && self.merged_revision == rev {
            return;
        }
        let mut rows = self.tree.cached_rows().to_vec();
        let mut missing: Vec<PathBuf> = self
            .missing
            .iter()
            .filter(|path| rows.iter().all(|row| &row.path != *path))
            .cloned()
            .collect();
        missing.sort();
        for path in missing {
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            // The parent row's children, when that folder is on screen.
            // Otherwise the file sits at the end. `index` is not a tree
            // node: `set_expanded` must not see it.
            let (depth, insert_at) = path
                .parent()
                .and_then(|parent| rows.iter().position(|row| row.path == parent))
                .map(|pos| {
                    let depth = rows[pos].depth + 1;
                    let parent_depth = rows[pos].depth;
                    let mut end = pos + 1;
                    while end < rows.len() && rows[end].depth > parent_depth {
                        end += 1;
                    }
                    (depth, end)
                })
                .unwrap_or((0, rows.len()));
            rows.insert(
                insert_at,
                Row {
                    index: usize::MAX,
                    depth,
                    name,
                    path,
                    kind: Kind::File { openable: true },
                    expanded: false,
                },
            );
        }
        self.merged_rows = rows;
        self.merged_revision = rev;
        self.missing_dirty = false;
    }

    fn rows(&mut self) -> &[Row] {
        self.ensure_rows();
        if self.missing.is_empty() {
            self.tree.cached_rows()
        } else {
            &self.merged_rows
        }
    }

    fn selected_pos(&mut self) -> Option<usize> {
        let selected = self.selected.clone()?;
        self.rows().iter().position(|row| row.path == selected)
    }

    fn move_by(&mut self, delta: isize) {
        let selected = self.selected.clone();
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let current = selected
            .as_deref()
            .and_then(|path| rows.iter().position(|row| row.path == path));
        let next = match current {
            None => {
                if delta < 0 {
                    rows.len() - 1
                } else {
                    0
                }
            }
            Some(index) => (index as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
        };
        let path = rows[next].path.clone();
        self.selected = Some(path);
        self.scroll_to = Some(next as f32 * ROW_H);
    }

    fn collapse_or_parent(&mut self) {
        let Some(pos) = self.selected_pos() else {
            return;
        };
        let (index, depth, expanded, is_dir, parent) = {
            let rows = self.rows();
            let row = &rows[pos];
            let parent = if row.depth == 0 || (row.kind.is_dir() && row.expanded) {
                None
            } else {
                rows[..pos]
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, candidate)| candidate.depth + 1 == row.depth)
                    .map(|(i, p)| (i, p.path.clone()))
            };
            (
                row.index,
                row.depth,
                row.expanded,
                row.kind.is_dir(),
                parent,
            )
        };
        if is_dir && expanded {
            self.tree.collapse(index);
            return;
        }
        if depth == 0 {
            return;
        }
        if let Some((parent_index, parent_path)) = parent {
            self.selected = Some(parent_path);
            self.scroll_to = Some(parent_index as f32 * ROW_H);
        }
    }

    fn expand_or_child(&mut self) {
        let Some(pos) = self.selected_pos() else {
            return;
        };
        let action = {
            let rows = self.rows();
            let row = &rows[pos];
            if !row.kind.is_dir() || row.kind.looped() {
                None
            } else if !row.expanded {
                Some(Ok(row.index))
            } else {
                rows.get(pos + 1)
                    .filter(|next| next.depth > row.depth)
                    .map(|next| Err(next.path.clone()))
            }
        };
        match action {
            Some(Ok(index)) => self.tree.set_expanded(index, true),
            Some(Err(child)) => self.selected = Some(child),
            None => {}
        }
    }

    fn activate(&mut self, output: &mut BrowserOutput) {
        let Some(pos) = self.selected_pos() else {
            return;
        };
        let row = self.rows()[pos].clone();
        self.activate_row(&row, output, false);
    }

    fn activate_row(&mut self, row: &Row, output: &mut BrowserOutput, pin: bool) {
        if row.kind.openable() {
            output.open_file = Some(OpenFile {
                path: row.path.clone(),
                pin,
            });
        } else if row.kind.is_dir() && !row.kind.looped() {
            self.tree.set_expanded(row.index, !row.expanded);
        }
    }

    fn rows_ui(&mut self, ui: &mut Ui, output: &mut BrowserOutput) {
        self.ensure_rows();
        let scroll_to = self.scroll_to.take();
        self.row_rects.clear();
        self.painted = 0;
        let mut area = ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt(self.id);
        let mut clicked: Option<(Row, bool)> = None;
        let mut menu = None;
        let mut dropped = None;
        {
            let rows: &[Row] = if self.missing.is_empty() {
                self.tree.cached_rows()
            } else {
                &self.merged_rows
            };
            let row_view = RowView {
                selected: &self.selected,
                current: &self.current,
                dirty: &self.dirty,
                changed: &self.changed,
                missing: &self.missing,
                theme: &self.theme,
            };
            let painted = &mut self.painted;
            let row_rects = &mut self.row_rects;
            let last_primary_click = &mut self.last_primary_click;
            let scroll_slot = &mut self.scroll_to;
            let id = self.id;
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                // Compare the row with the range on screen, not with the height
                // alone. A row above the window has a small absolute offset, and
                // a row one past the bottom should move by one row.
                if let Some(row_y) = scroll_to {
                    let viewport = ui.available_height();
                    if viewport <= ROW_H {
                        *scroll_slot = Some(row_y);
                    } else {
                        // ScrollArea salts the id again, so load the same `IdSalt`.
                        let scroll_id = ui.make_persistent_id(egui::IdSalt::new(id));
                        let current =
                            egui::containers::scroll_area::State::load(ui.ctx(), scroll_id)
                                .map(|state| state.unclamped_offset().y)
                                .unwrap_or(0.0);
                        if let Some(offset) = offset_to_reveal(row_y, current, viewport) {
                            area = area.vertical_scroll_offset(offset);
                        }
                    }
                }
                area.show_rows(ui, ROW_H, rows.len(), |ui, range| {
                    *painted = range.len();
                    for index in range {
                        let row = &rows[index];
                        if let Some(response) = row_view.paint_row(ui, row) {
                            row_rects.insert(row.path.clone(), response.rect);
                            // A double click is two primary clicks on this path.
                            // egui's count does not remember the row, and another
                            // button inside the window advances it too.
                            if response.clicked() {
                                let openable = row.kind.openable();
                                let again =
                                    repeats_primary_click(last_primary_click, ui, &row.path);
                                clicked = Some((row.clone(), again && openable));
                            }
                            response.dnd_set_drag_payload(Dragged(row.path.clone()));
                            let target = Self::drop_dir(row);
                            // A row can't go into itself or where it already is.
                            let accepts = |dragged: &Dragged| {
                                target.as_ref().is_some_and(|dir| {
                                    !dir.starts_with(&dragged.0) && dragged.0.parent() != Some(dir)
                                })
                            };
                            if let Some(dragged) = response.dnd_hover_payload::<Dragged>()
                                && accepts(&dragged)
                            {
                                ui.painter().rect_stroke(
                                    response.rect.shrink(1.0),
                                    2.0,
                                    egui::Stroke::new(1.5, row_view.theme.caret),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if let Some(dragged) = response.dnd_release_payload::<Dragged>()
                                && accepts(&dragged)
                                && let Some(dir) = target.clone()
                            {
                                dropped = Some((dragged.0.clone(), dir));
                            }
                            response.context_menu(|ui| {
                                let path = row.path.clone();
                                if ui.button("Rename…").clicked() {
                                    menu = Some(MenuAction::Rename(path.clone()));
                                    ui.close();
                                }
                                if ui.button("Move to…").clicked() {
                                    menu = Some(MenuAction::MoveTo(path.clone()));
                                    ui.close();
                                }
                                if ui.button("Move to Trash").clicked() {
                                    menu = Some(MenuAction::Trash(path.clone()));
                                    ui.close();
                                }
                                if let Some(dir) = Self::drop_dir(row) {
                                    if ui.button("New file here…").clicked() {
                                        menu = Some(MenuAction::NewFileIn(dir.clone()));
                                        ui.close();
                                    }
                                    if ui.button("New folder here…").clicked() {
                                        menu = Some(MenuAction::NewFolderIn(dir));
                                        ui.close();
                                    }
                                }
                            });
                        }
                    }
                });
            });
        }
        if let Some((row, pin)) = clicked {
            self.selected = Some(row.path.clone());
            ui.memory_mut(|m| m.request_focus(self.id));
            self.activate_row(&row, output, pin);
        }
        output.dropped = output.dropped.take().or(dropped);
        match menu {
            Some(MenuAction::Rename(path)) => output.rename = Some(path),
            Some(MenuAction::MoveTo(path)) => output.move_to = Some(path),
            Some(MenuAction::Trash(path)) => output.trash = Some(path),
            Some(MenuAction::NewFileIn(dir)) => {
                // New file goes into the selected folder.
                self.selected = Some(dir);
                output.new_file = true;
            }
            Some(MenuAction::NewFolderIn(dir)) => {
                self.selected = Some(dir);
                output.new_folder = true;
            }
            None => {}
        }
    }
}

/// Records a primary click on `path`. True when the previous primary
/// click was this same path and still inside the double-click window.
fn repeats_primary_click(
    last_primary_click: &mut Option<(PathBuf, f64)>,
    ui: &Ui,
    path: &Path,
) -> bool {
    let now = ui.input(|input| input.time);
    let delay = ui
        .ctx()
        .options(|options| options.input_options.max_double_click_delay);
    let again = last_primary_click
        .as_ref()
        .is_some_and(|(prev, at)| prev == path && now >= *at && now - *at < delay);
    *last_primary_click = Some((path.to_path_buf(), now));
    again
}

impl RowView<'_> {
    fn paint_row(&self, ui: &mut Ui, row: &Row) -> Option<Response> {
        let width = ui.available_width();
        if !width.is_finite() {
            return None;
        }
        // Not focusable: arrow keys move egui focus to the next focusable
        // widget, which would take the tree's keys after one press.
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, ROW_H), Sense::CLICK | Sense::DRAG);
        let selected = self.selected.as_deref() == Some(row.path.as_path());
        let current = self.current.as_deref() == Some(row.path.as_path());
        if selected {
            ui.painter().rect_filled(rect, 0.0, self.theme.selection);
        } else if current {
            ui.painter().rect_filled(rect, 0.0, self.theme.current_row);
        }
        if current {
            ui.painter().rect_filled(
                Rect::from_min_max(rect.min, pos2(rect.left() + 2.0, rect.bottom())),
                0.0,
                self.theme.caret,
            );
        }
        let indent = rect.left() + 8.0 + row.depth as f32 * 14.0;
        let marker = if row.kind.is_dir() {
            if row.expanded { "▾" } else { "▸" }
        } else {
            " "
        };
        let mut label = row.name.clone();
        if row.kind.unreadable() {
            label.push_str("  unreadable");
        } else if row.kind.looped() {
            label.push_str("  loop");
        }
        let color = if row.kind.is_dir() || row.kind.openable() {
            self.theme.text
        } else {
            self.theme.markup
        };
        let font = FontId::proportional(13.0);
        ui.painter().text(
            pos2(indent, rect.center().y),
            Align2::LEFT_CENTER,
            marker,
            font.clone(),
            self.theme.markup,
        );
        let name_x = indent + 16.0;
        let mut marks = Vec::new();
        if self.dirty.contains(&row.path) {
            marks.push("●");
        }
        if self.changed.contains(&row.path) {
            marks.push("↻");
        }
        if self.missing.contains(&row.path) {
            marks.push("✕");
        }
        if marks.is_empty() {
            ui.painter().text(
                pos2(name_x, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                font,
                color,
            );
        } else {
            // Leave room for the marks at the end of the row. A long name
            // otherwise pushes them past the clip.
            let gap = 6.0;
            let mark_width: f32 = marks
                .iter()
                .map(|mark| {
                    ui.painter()
                        .layout_no_wrap((*mark).to_owned(), font.clone(), color)
                        .size()
                        .x
                        + gap
                })
                .sum();
            let name_width = (rect.right() - name_x - mark_width).max(0.0);
            let name = fit_row_label(ui, label, font.clone(), color, name_width);
            let name_pos = pos2(name_x, rect.center().y - name.size().y * 0.5);
            let painted = name.size().x;
            ui.painter().galley(name_pos, name, color);
            let mut mark_x = name_x + painted + gap;
            for mark in marks {
                let width = ui
                    .painter()
                    .layout_no_wrap(mark.to_owned(), font.clone(), color)
                    .size()
                    .x;
                if mark_x + width > rect.right() {
                    mark_x = (rect.right() - width).max(rect.left());
                }
                ui.painter().text(
                    pos2(mark_x, rect.center().y),
                    Align2::LEFT_CENTER,
                    mark,
                    font.clone(),
                    color,
                );
                mark_x += width + gap;
            }
        }
        Some(response)
    }
}

/// One line, cut with … so a long filename stays within `max_width`.
fn fit_row_label(
    ui: &Ui,
    text: String,
    font: FontId,
    color: egui::Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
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

impl Drop for FileBrowser {
    fn drop(&mut self) {
        let _ = self.tx.send(Job::Stop);
    }
}

/// Smallest offset that puts `[row_y, row_y + ROW_H]` inside the window.
/// `None` when it is already fully visible, so a visible row is not pinned
/// to the top (that scrolls the rows above it under the header).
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

fn spawn_lister() -> (Sender<Job>, Receiver<Listed>, Arc<AtomicU64>) {
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (done_tx, done_rx) = mpsc::channel();
    let epoch = Arc::new(AtomicU64::new(1));
    let epoch_worker = Arc::clone(&epoch);
    std::thread::spawn(move || {
        while let Ok(job) = job_rx.recv() {
            match job {
                Job::Stop => break,
                Job::List(pending, ticket) => {
                    let Pending {
                        index,
                        generation,
                        path,
                        show_all,
                    } = pending;
                    // read_dir of a large folder must not run on the UI thread.
                    // The epoch aborts it when the root changes mid-listing.
                    let result = list_dir(&path, show_all, Some((&epoch_worker, ticket)));
                    if done_tx
                        .send(Listed {
                            ticket,
                            index,
                            generation,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    (job_tx, done_rx, epoch)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use super::*;

    fn pump(browser: &mut FileBrowser, ctx: &egui::Context, time: f64) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
            time: Some(time),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            browser.show(ui);
        });
        out.textures_delta.clear();
    }

    #[test]
    fn a_missing_folder_does_not_keep_the_reveal() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.md"), "a\n").unwrap();
        let mut browser = FileBrowser::new(dir.path());
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let start = Instant::now();
        while !browser.row_names().iter().any(|name| name == "a.md") {
            time += 1.0 / 60.0;
            pump(&mut browser, &ctx, time);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "root was not listed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let pics = dir.path().join("Pics");
        browser.note_dir_created(&pics);
        assert_eq!(browser.reveal_path.as_deref(), Some(pics.as_path()));

        let start = Instant::now();
        while browser.reveal_path.is_some() {
            time += 1.0 / 60.0;
            pump(&mut browser, &ctx, time);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "a missing folder kept its reveal"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(browser.selected.as_deref(), Some(pics.as_path()));

        fs::create_dir(&pics).unwrap();
        browser.refresh_dir(dir.path());
        let start = Instant::now();
        while !browser.row_names().iter().any(|name| name == "Pics") {
            time += 1.0 / 60.0;
            pump(&mut browser, &ctx, time);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "Pics was not listed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(browser.reveal_path.is_none());
        assert_ne!(browser.selected.as_deref(), Some(pics.as_path()));
        assert_eq!(browser.new_file_dir(), dir.path());
    }

    #[test]
    fn a_deleted_open_file_keeps_a_row_marked_missing() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut browser = FileBrowser::new(dir.path());
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let start = Instant::now();
        while !browser.row_names().iter().any(|name| name == "a.md") {
            time += 1.0 / 60.0;
            pump(&mut browser, &ctx, time);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "root was not listed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::remove_file(&a).unwrap();
        browser.refresh_dir(dir.path());
        let start = Instant::now();
        while browser.row_names().iter().any(|name| name == "a.md") {
            time += 1.0 / 60.0;
            pump(&mut browser, &ctx, time);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "the listing kept the deleted file"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut missing = std::collections::HashSet::new();
        missing.insert(a.clone());
        browser.set_missing(&missing);
        browser.selected = Some(b.clone());
        browser.move_by(1);
        assert_eq!(browser.selected.as_deref(), Some(a.as_path()));

        time += 1.0 / 60.0;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
            time: Some(time),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            browser.show(ui);
        });
        let row = browser
            .row_rect(&a)
            .expect("the missing file still has a row");
        fn centers(shape: &egui::Shape, text: &str, out: &mut Vec<egui::Pos2>) {
            match shape {
                egui::Shape::Text(painted) if painted.galley.text() == text => {
                    out.push(
                        painted
                            .galley
                            .rect
                            .translate(painted.pos.to_vec2())
                            .center(),
                    );
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        centers(shape, text, out);
                    }
                }
                _ => {}
            }
        }
        let mut marks = Vec::new();
        for clip in &out.shapes {
            centers(&clip.shape, "✕", &mut marks);
        }
        assert!(
            marks.iter().any(|mark| row.contains(*mark)),
            "the sidebar still shows ✕ after the listing drops the file"
        );
    }

    #[test]
    fn watch_init_failure_is_not_retried_and_rows_avoid_cloning_tree() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "a\n").unwrap();
        let mut browser = FileBrowser::new(dir.path());
        browser.tree.load_pending();

        // A failed watcher init backs off instead of retrying every frame,
        // and recovers when the user refreshes or switches roots.
        let mut attempts = 0usize;
        for _ in 0..5 {
            browser.init_watch_with(|| {
                attempts += 1;
                Err(io::Error::other("inotify limit"))
            });
        }
        assert_eq!(attempts, 1);
        assert!(matches!(browser.watch, WatchState::Unavailable(_)));

        browser.refresh();
        browser.init_watch_with(|| {
            attempts += 1;
            Err(io::Error::other("still busy"))
        });
        assert_eq!(attempts, 2);
        assert!(matches!(browser.watch, WatchState::Unavailable(_)));

        // When `missing` is empty, `rows()` borrows `tree.cached_rows()` directly.
        let ptr_rows = browser.rows().as_ptr();
        let ptr_tree = browser.tree.cached_rows().as_ptr();
        assert_eq!(ptr_rows, ptr_tree);
        assert!(browser.merged_rows.is_empty());

        // When `missing` is non-empty, `merged_rows` is cached across repeated calls.
        let ghost = dir.path().join("ghost.md");
        let mut missing = HashSet::new();
        missing.insert(ghost.clone());
        browser.set_missing(&missing);
        assert_eq!(browser.rows().len(), 2);
        let merged_ptr = browser.merged_rows.as_ptr();
        assert_eq!(browser.rows().as_ptr(), merged_ptr);

        // Clearing `missing` returns to borrowing `tree.cached_rows()` directly.
        browser.set_missing(&HashSet::new());
        assert_eq!(browser.rows().as_ptr(), browser.tree.cached_rows().as_ptr());
        assert!(browser.merged_rows.is_empty());
    }
}
