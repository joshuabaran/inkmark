use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Key, Modifiers, Rect, RichText, Stroke, UiBuilder, ViewportCommand, pos2,
};
use inkmark_buffer::{
    DiffState, DiskStamp, DiskStatus, Document, LineEnding, OpenError, Rope, Selection,
};
use inkmark_files::{
    Launch, NewFileError, NewFolderError, SystemTrash, Trash, choose_root, create_new_file,
    create_new_folder, move_into, rename,
};
use inkmark_parse::{GfmParser, ParseState};
use inkmark_text::Fonts;
use inkmark_view::keys::{self, Action, Scope};
use inkmark_view::{BrowserOutput, Cheatsheet, CodeView, FileBrowser, LiveView, ScrollPos, theme};

/// Font sizes, in points, unless config.toml sets them, and line height as
/// a multiple of the size.
const CODE_SIZE: f32 = 14.0;
const TEXT_SIZE: f32 = 16.0;
const CODE_LINE: f32 = 21.0 / 14.0;
const TEXT_LINE: f32 = 26.0 / 16.0;

/// How long a key hint stays in the status bar.
const HINT_TIME: Duration = Duration::from_secs(4);
/// Quiet period before a continuous zoom gesture writes the layout file.
const ZOOM_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

/// How often we look for changes made to the file by other programs.
const DISK_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Files larger than this prompt to reload instead of re-reading on the UI thread.
const SILENT_RELOAD_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Ctrl+Shift+T remembers this many closed tabs. Older ones are dropped.
const CLOSED_TABS: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Code,
    Live,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BaselinePolicy {
    Reset,
    Keep,
}

mod bug_report;
mod config;
mod findbar;
mod folder_search;
mod gotoline;
mod layout;
mod links;
mod measure;
mod os_theme;
mod outline;
mod palette;
mod print;
mod recent;
mod recovery;
mod save;
mod session;
mod session_tabs;
mod tabs;

use save::{ConflictCheck, SaveOutcome, SaveQueue, SaveRequest, SaveResult};

use findbar::FindState;
use folder_search::{FolderSearch, SearchChoice, SearchOpen};
use gotoline::GoToLine;
pub(crate) use layout::Mode;
use palette::{HeadingItem, OpenTabInfo, Palette, PaletteChoice, PaletteContext, PaletteMode};
mod sidebar;

const USAGE: &str = "\
Usage: inkmark [FILE... | FOLDER]
       inkmark --export-html <INPUT> [-o <OUTPUT>]
       inkmark --export-pdf <INPUT> [-o <OUTPUT>]

  FILE...  open one or more files beside the restored tabs, browsing
           the first file's folder (a missing path becomes a new file)
  FOLDER   browse it, with nothing open (or with FILE... to browse
           that folder while opening those files)
           (no argument: restore the last session's tabs,
            browsing the current directory)

Options:
  --export-html <INPUT>  export Markdown to standalone HTML (- reads stdin)
  --export-pdf <INPUT>   export Markdown to PDF (- reads stdin)
  -o, --output <OUTPUT>  write exported output to OUTPUT (- or omitted: stdout)
  -h, --help             show this help
  -V, --version          show the version
  --list-keys            print key bindings, as config.toml
  --bug-report           print system info and session log for a bug report
  --                     treat what follows as a path, even if it starts with -";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportFormat {
    Html,
    Pdf,
}

impl ExportFormat {
    fn flag(self) -> &'static str {
        match self {
            Self::Html => "--export-html",
            Self::Pdf => "--export-pdf",
        }
    }
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run(Vec<PathBuf>),
    Export {
        format: ExportFormat,
        input: PathBuf,
        output: Option<PathBuf>,
    },
    Help,
    Version,
    ListKeys,
    BugReport,
}

fn set_export_flag(
    export: &mut Option<(ExportFormat, PathBuf)>,
    format: ExportFormat,
    input: PathBuf,
) -> Result<(), String> {
    if let Some((prev, _)) = export {
        if *prev == format {
            return Err(format!("{} given more than once", format.flag()));
        }
        return Err("--export-html and --export-pdf cannot be used together".to_owned());
    }
    *export = Some((format, input));
    Ok(())
}

fn parse_args(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Command, String> {
    let mut iter = args.into_iter();
    let mut paths = Vec::new();
    let mut export: Option<(ExportFormat, PathBuf)> = None;
    let mut export_output: Option<PathBuf> = None;
    let mut options_done = false;
    while let Some(arg) = iter.next() {
        let text = arg.to_str().unwrap_or_default();
        if !options_done {
            match text {
                "--" => {
                    options_done = true;
                    continue;
                }
                "-h" | "--help" => return Ok(Command::Help),
                "-V" | "--version" => return Ok(Command::Version),
                "--list-keys" => return Ok(Command::ListKeys),
                "--bug-report" => return Ok(Command::BugReport),
                "--export-html" | "--export-pdf" => {
                    let format = if text == "--export-pdf" {
                        ExportFormat::Pdf
                    } else {
                        ExportFormat::Html
                    };
                    if let Some((prev, _)) = export {
                        if prev == format {
                            return Err(format!("{} given more than once", format.flag()));
                        }
                        return Err(
                            "--export-html and --export-pdf cannot be used together".to_owned()
                        );
                    }
                    let next = iter
                        .next()
                        .ok_or_else(|| format!("{} requires an input file", format.flag()))?;
                    if next
                        .to_str()
                        .is_some_and(|s| s.starts_with('-') && s.len() > 1)
                    {
                        return Err(format!("{} requires an input file", format.flag()));
                    }
                    export = Some((format, PathBuf::from(next)));
                    continue;
                }
                "-o" | "--output" => {
                    if export_output.is_some() {
                        return Err("-o/--output given more than once".to_owned());
                    }
                    let next = iter
                        .next()
                        .ok_or_else(|| "-o/--output requires an output path".to_owned())?;
                    if next
                        .to_str()
                        .is_some_and(|s| s.starts_with('-') && s.len() > 1)
                    {
                        return Err("-o/--output requires an output path".to_owned());
                    }
                    export_output = Some(PathBuf::from(next));
                    continue;
                }
                _ => {
                    if let Some(val) = text.strip_prefix("--export-html=") {
                        if val.is_empty() {
                            return Err("--export-html requires an input file".to_owned());
                        }
                        set_export_flag(&mut export, ExportFormat::Html, PathBuf::from(val))?;
                        continue;
                    }
                    if let Some(val) = text.strip_prefix("--export-pdf=") {
                        if val.is_empty() {
                            return Err("--export-pdf requires an input file".to_owned());
                        }
                        set_export_flag(&mut export, ExportFormat::Pdf, PathBuf::from(val))?;
                        continue;
                    }
                    if let Some(val) = text.strip_prefix("--output=") {
                        if export_output.is_some() {
                            return Err("-o/--output given more than once".to_owned());
                        }
                        if val.is_empty() {
                            return Err("-o/--output requires an output path".to_owned());
                        }
                        export_output = Some(PathBuf::from(val));
                        continue;
                    }
                    if text.starts_with('-') && text.len() > 1 {
                        return Err(format!("unknown option {text}"));
                    }
                }
            }
        }
        paths.push(PathBuf::from(arg));
    }

    if let Some((format, input)) = export {
        if !paths.is_empty() {
            return Err(format!("unexpected extra arguments with {}", format.flag()));
        }
        return Ok(Command::Export {
            format,
            input,
            output: export_output,
        });
    }
    if export_output.is_some() {
        return Err("-o/--output requires --export-html or --export-pdf".to_owned());
    }
    Ok(Command::Run(paths))
}

fn same_disk_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    same_file(a, b)
}

struct CliExportInput {
    src: String,
    base_dir: Option<PathBuf>,
    fallback_title: Option<String>,
}

fn read_cli_export_input(input: &Path) -> Result<CliExportInput, String> {
    use inkmark_buffer::file::MAX_FILE_BYTES;
    use std::io::Read;

    if input == Path::new("-") {
        let mut raw = Vec::new();
        std::io::stdin()
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|e| format!("failed to read stdin: {e}"))?;
        if raw.len() as u64 > MAX_FILE_BYTES {
            return Err(format!(
                "stdin exceeds {} MiB limit",
                MAX_FILE_BYTES / (1024 * 1024)
            ));
        }
        let src = String::from_utf8(raw).map_err(|_| "stdin is not valid UTF-8".to_owned())?;
        let base_dir = std::env::current_dir().ok();
        Ok(CliExportInput {
            src,
            base_dir,
            fallback_title: None,
        })
    } else {
        let (raw, _) = inkmark_buffer::file::read_regular_bounded(input, MAX_FILE_BYTES)
            .map_err(|e| format!("{}: {e}", input.display()))?;
        let src = String::from_utf8(raw)
            .map_err(|_| format!("{}: file is not valid UTF-8", input.display()))?;
        let base_dir = input
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok());
        let fallback_title = input
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        Ok(CliExportInput {
            src,
            base_dir,
            fallback_title,
        })
    }
}

fn run_cli_export(format: ExportFormat, input: &Path, output: Option<&Path>) -> Result<(), String> {
    use std::io::{IsTerminal, Write};

    if format == ExportFormat::Pdf
        && output.is_none_or(|o| o == Path::new("-"))
        && std::io::stdout().is_terminal()
    {
        return Err("refusing to write binary PDF to a terminal; use -o".to_owned());
    }

    if input != Path::new("-")
        && let Some(out) = output
        && out != Path::new("-")
        && same_disk_file(input, out)
    {
        return Err(format!(
            "{}: refusing to overwrite input file",
            out.display()
        ));
    }

    let loaded = read_cli_export_input(input)?;
    let export_opts = inkmark_export::ExportOptions {
        base_dir: loaded.base_dir.as_deref(),
        fallback_title: loaded.fallback_title.as_deref(),
        ..Default::default()
    };
    let bytes = match format {
        ExportFormat::Html => inkmark_export::export_html_document(
            &loaded.src,
            &export_opts,
            &inkmark_export::HtmlOptions::default(),
        )
        .into_bytes(),
        ExportFormat::Pdf => inkmark_export::export_pdf(
            &loaded.src,
            &export_opts,
            &inkmark_export::PdfOptions::default(),
        )
        .map_err(|e| format!("PDF export failed: {e}"))?,
    };
    match output {
        Some(out) if out != Path::new("-") => {
            inkmark_buffer::file::write_atomic(out, |w| w.write_all(&bytes))
                .map(|_| ())
                .map_err(|e| format!("{}: {e}", out.display()))
        }
        _ => {
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(&bytes)
                .and_then(|()| stdout.flush())
                .map_err(|e| format!("failed to write stdout: {e}"))
        }
    }
}

fn push_distinct_errors(errors: &mut Vec<String>, message: &str) {
    for part in message.split(". ") {
        if !part.is_empty() && !errors.iter().any(|existing| existing == part) {
            errors.push(part.to_owned());
        }
    }
}

fn main() -> eframe::Result {
    let start = Instant::now();
    let paths = match parse_args(std::env::args_os().skip(1)) {
        Ok(Command::Run(paths)) => paths,
        Ok(Command::Export {
            format,
            input,
            output,
        }) => {
            if let Err(message) = run_cli_export(format, &input, output.as_deref()) {
                eprintln!("inkmark: {message}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Ok(Command::Help) => {
            println!("inkmark {}\n\n{USAGE}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(Command::Version) => {
            println!("inkmark {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(Command::ListKeys) => {
            // stdout is pasteable TOML. Problems (a bad file, a bad chord)
            // go to stderr and don't change the exit status.
            let (text, problems) = config::list_keys();
            print!("{text}");
            for problem in problems {
                eprintln!("{problem}");
            }
            return Ok(());
        }
        Ok(Command::BugReport) => {
            if let Err(err) = bug_report::write_to_stdout(&bug_report::collect_and_format()) {
                eprintln!("inkmark: failed to write bug report: {err}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Err(message) => {
            eprintln!("inkmark: {message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let launch = match choose_root(&paths, &cwd) {
        Ok(launch) => launch,
        Err(message) => {
            eprintln!("inkmark: {message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let explicit_args = !paths.is_empty();
    session::init();
    // `with_active` is ignored on Wayland. The e2e script asks Hyprland not
    // to focus a window whose app id is `inkmark-e2e`.
    let e2e = std::env::var_os("INKMARK_E2E").is_some();
    let viewport = egui::ViewportBuilder::default()
        .with_title(if e2e { "inkmark e2e" } else { "inkmark" })
        .with_app_id(if e2e { "inkmark-e2e" } else { "inkmark" })
        .with_inner_size(if e2e { [480.0, 320.0] } else { [1200.0, 800.0] })
        .with_active(!e2e);
    let options = eframe::NativeOptions {
        viewport,
        // CRO-109: keep `run_and_return: true` so eframe's `save_and_destroy`
        // drops `egui_winit::State` and joins `smithay-clipboard` while
        // `EVENT_LOOP` still owns `wl_display` on Wayland.
        run_and_return: true,
        ..Default::default()
    };
    // Built with `--features glow`, INKMARK_RENDERER=glow picks OpenGL over wgpu.
    #[cfg(feature = "glow")]
    let options = eframe::NativeOptions {
        renderer: if bug_report::renderer_uses_glow(
            std::env::var("INKMARK_RENDERER").ok().as_deref(),
        ) {
            eframe::Renderer::Glow
        } else {
            eframe::Renderer::Wgpu
        },
        ..options
    };
    let result = eframe::run_native(
        "inkmark",
        options,
        Box::new(move |cc| {
            let mut app = App::new(&cc.egui_ctx, launch, explicit_args);
            app.measure = measure::Measure::from_env(start);
            Ok(Box::new(app))
        }),
    );
    match &result {
        Ok(()) => session::line("event_loop returned ok"),
        Err(err) => session::line(&format!("event_loop returned error: {err}")),
    }
    result
}

/// The chrome is Hack, which has the folder and unsaved marks. Hack is
/// inserted in front of egui's own proportional list, so those fallback
/// faces stay whatever this egui version ships. The document is
/// cosmic-text and is not affected.
fn install_ui_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.insert(0, "Hack".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// The open file's state on disk, when it needs the user's attention.
/// Errors are shown separately, so one never hides the other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Banner {
    /// Another program changed the file since we loaded or saved it.
    DiskChanged,
    DiskMissing,
    /// Unsaved edits from a previous session are waiting on a decision.
    Recovery,
}

/// An unresolved crash-recovery swap attached to a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingRecovery {
    File {
        swap_path: PathBuf,
        missing_on_disk: bool,
    },
    Untitled {
        swap_path: PathBuf,
    },
}

impl PendingRecovery {
    fn swap_path(&self) -> &Path {
        match self {
            Self::File { swap_path, .. } | Self::Untitled { swap_path } => swap_path,
        }
    }
}

/// A save or discard the user has not answered yet.
///
/// `Close` is the window, and one tab is unsaved: the id is that tab, so
/// the prompt still names it if another tab is showing when the answer
/// comes back. `CloseAll` is the window, and more than one tab is unsaved.
/// `CloseTab` is that tab only. The strip index can move before the answer
/// comes back, so both single-tab questions store the stable id.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Confirm {
    Close(u64),
    CloseAll,
    CloseTab(u64),
}

/// Pending close actions waiting on in-flight saves.
///
/// Multiple tabs can defer closing concurrently, and a window close can wait
/// alongside them. An error or abort on one tab cancels that tab's deferred
/// close and any pending window close (so the window never closes with
/// unsaved work), while leaving unrelated tabs' deferred closes intact.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AfterSave {
    /// Close the window once every tab is saved.
    window: bool,
    /// Tabs to close once their own pending saves finish cleanly.
    tabs: Vec<u64>,
}

impl AfterSave {
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        !self.window && self.tabs.is_empty()
    }

    fn defer_window(&mut self) {
        self.window = true;
    }

    fn defer_tab(&mut self, id: u64) {
        if !self.tabs.contains(&id) {
            self.tabs.push(id);
        }
    }

    fn cancel_tab(&mut self, id: u64) {
        self.tabs.retain(|&pending| pending != id);
    }

    fn cancel_tab_and_window(&mut self, id: u64) {
        self.cancel_tab(id);
        self.window = false;
    }

    fn clear(&mut self) {
        self.window = false;
        self.tabs.clear();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DialogKind {
    Open,
    /// Save As for this tab. The picker outlives the tab that was on screen
    /// when it opened.
    SaveAs(u64),
    ExportHtml {
        tab_id: u64,
        default_name: String,
    },
    ExportPdf {
        tab_id: u64,
        default_name: String,
        open_after: bool,
    },
    Folder,
    /// Pick the folder to move this file or folder into.
    MoveTo(PathBuf),
}

enum DialogResult {
    Open(Option<PathBuf>),
    /// The tab that opened Save As, and the path it chose.
    SaveAs(u64, Option<PathBuf>),
    ExportHtml(u64, Option<PathBuf>),
    ExportPdf(u64, Option<PathBuf>, bool),
    Folder(Option<PathBuf>),
    MoveTo(PathBuf, Option<PathBuf>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PrintFallback {
    tab_id: u64,
    detail: String,
}

struct ExportDone {
    label: String,
    open_path: Option<PathBuf>,
}

#[cfg(test)]
type PrintHook = Arc<dyn Fn(&print::PrintJob) -> print::PrintOutcome + Send + Sync>;

/// A place in a document to come back to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    path: Option<PathBuf>,
    offset: usize,
}

/// How a navigation got where it's going, for the history.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Travel {
    /// Following a link: a new way forward.
    Follow,
    /// Alt+Left or Alt+Right to this place (taken off its stack).
    Back(Place),
    Forward(Place),
}

/// What to do once a file opened by following a link is parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Jump {
    Anchor(String),
    Offset(usize),
    /// A folder-search match. `text` is what the range covered when it was found.
    Select {
        range: std::ops::Range<usize>,
        text: String,
    },
}

/// A caret placement waiting on the tab an open landed in. Applied once
/// that tab's parse has settled, even if another tab is showing. Dropped
/// if that tab is gone or its file is no longer `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingJump {
    tab: u64,
    path: PathBuf,
    jump: Jump,
}

/// A history change waiting on the tab an open landed in. Committed once
/// that tab is open on `path`, undone if the open failed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingHistory {
    tab: u64,
    path: PathBuf,
    here: Place,
    travel: Travel,
}

#[derive(Clone)]
struct RenamePrompt {
    path: PathBuf,
    name: String,
    error: Option<String>,
    /// Select this many leading chars when the prompt first shows.
    select: Option<usize>,
}

#[derive(Clone)]
struct NewFilePrompt {
    dir: PathBuf,
    name: String,
    error: Option<String>,
}

enum TabKind {
    Markdown {
        parse: Box<ParseState>,
        live: Box<LiveView>,
    },
    PlainText {
        read_only: bool,
    },
}

fn plain_text_read_only_for_path(path: &Path) -> Option<bool> {
    match path
        .file_name()
        .and_then(|name| name.to_str())
        .map(inkmark_files::file_kind)
    {
        Some(inkmark_files::FileKind::PlainText { read_only }) => Some(read_only),
        _ => None,
    }
}

fn plain_text_read_only_for_doc(doc: &Document) -> Option<bool> {
    doc.path().and_then(plain_text_read_only_for_path)
}

fn is_preview_fallback_error(err: &OpenError) -> bool {
    matches!(
        err,
        OpenError::InvalidUtf8 { .. } | OpenError::Binary { .. }
    ) || matches!(err, OpenError::Io(e) if e.kind() == std::io::ErrorKind::FileTooLarge)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AutosaveState {
    #[default]
    Idle,
    Pending {
        epoch: u64,
        due: Instant,
    },
    Attempted {
        epoch: u64,
    },
}

/// One open document: its text, its undo stack, and the view state that
/// belongs to it. The window holds a list of these.
///
/// Each tab's panes take egui ids from `id`, so scroll and focus stay
/// with that tab.
///
/// Keys, font size, line height, and the minimap flags are window
/// settings. `install_keys`, `apply_settings`, and the minimap toggle
/// write them onto every tab that already exists. A tab added later is
/// built from the active tab, which those writers have already updated.
struct Tab {
    /// Stable for the life of the tab. The first tab is 1.
    id: u64,
    /// Bumped whenever `doc` is replaced (open into slot, reload) so stale
    /// background save completions never commit against a different document.
    doc_gen: u64,
    doc: Document,
    code: CodeView,
    kind: TabKind,
    changes: DiffState,
    /// The pane with keyboard focus (or that last had it).
    focus: Pane,
    banner: Option<Banner>,
    /// An external change or deletion not yet answered. Shown on the tab
    /// and the sidebar immediately. The banner waits until the tab is showing.
    disk: Option<Banner>,
    failed_reload_stamp: Option<DiskStamp>,
    /// Query and matches for this document. The bar's open flag is on `App`.
    find: FindState,
    /// Replaced by the next preview open. A double click or an edit clears
    /// it. The strip draws the title in italic while it is set.
    preview: bool,
    /// Unresolved crash-recovery swap from a previous session.
    recovery: Option<PendingRecovery>,
    /// Document epoch last flushed to the swap file (or last seen clean).
    recovery_epoch: u64,
    /// Document epoch last observed by crash recovery and autosave timers.
    dirty_seen_epoch: u64,
    /// Opt-in autosave timer and attempt state for this tab.
    autosave: AutosaveState,
    /// True after the user dismissed a missing-file banner while the path is
    /// still absent on disk; pauses autosave until a manual save or new stamp.
    acknowledged_missing: bool,
    /// When the next debounced swap write is due.
    recovery_due: Option<Instant>,
    /// When the buffer first became dirty since the last swap write (for max checkpoint interval).
    recovery_first_dirty: Option<Instant>,
    /// Stable random identifier for an untitled tab's swap file.
    recovery_id: Option<String>,
    /// Exact swap file currently on disk for this tab.
    recovery_path: Option<PathBuf>,
}

impl Tab {
    fn title(&self) -> String {
        self.doc
            .path()
            .and_then(|path| path.file_name())
            .map_or_else(
                || "untitled".into(),
                |name| name.to_string_lossy().into_owned(),
            )
    }

    fn is_plain_text(&self) -> bool {
        matches!(self.kind, TabKind::PlainText { .. })
    }

    fn is_read_only(&self) -> bool {
        matches!(self.kind, TabKind::PlainText { read_only: true })
    }

    fn markdown(&self) -> Option<(&ParseState, &LiveView)> {
        match &self.kind {
            TabKind::Markdown { parse, live } => Some((parse, live)),
            TabKind::PlainText { .. } => None,
        }
    }

    fn markdown_mut(&mut self) -> Option<(&mut ParseState, &mut LiveView)> {
        match &mut self.kind {
            TabKind::Markdown { parse, live } => Some((parse, live)),
            TabKind::PlainText { .. } => None,
        }
    }

    fn parse(&self) -> Option<&ParseState> {
        self.markdown().map(|(parse, _)| parse)
    }

    fn parse_mut(&mut self) -> Option<&mut ParseState> {
        self.markdown_mut().map(|(parse, _)| parse)
    }

    fn live(&self) -> Option<&LiveView> {
        self.markdown().map(|(_, live)| live)
    }

    fn live_mut(&mut self) -> Option<&mut LiveView> {
        self.markdown_mut().map(|(_, live)| live)
    }

    fn selection(&self) -> inkmark_buffer::Selection {
        match (&self.kind, self.focus) {
            (TabKind::Markdown { live, .. }, Pane::Live) => live.selection(),
            _ => self.code.selection(),
        }
    }

    fn is_composing(&self) -> bool {
        self.code.is_composing() || self.live().is_some_and(LiveView::is_composing)
    }

    fn clear_recovery(&mut self, delete_swap: bool) {
        if delete_swap {
            if let Some(path) = self.recovery_path.take() {
                recovery::remove_swap(&path);
            }
            if let Some(pending) = &self.recovery {
                recovery::remove_swap(pending.swap_path());
            }
        }
        self.recovery = None;
        self.recovery_id = None;
        self.recovery_due = None;
        self.recovery_first_dirty = None;
        let epoch = self.doc.epoch();
        self.recovery_epoch = epoch;
        self.dirty_seen_epoch = epoch;
        self.autosave = AutosaveState::Idle;
    }
}

/// What `open_existing` did with a path that was supposed to be a file.
enum ExistingOpen {
    Opened,
    /// Not on disk. The caller drops it. A new file is not created.
    Missing,
    /// On disk, but it could not be read. `String` is the banner text.
    Failed(String),
}

/// A tab Ctrl+Shift+T can open again. The text is not kept: the file is
/// read from disk, at this caret and scroll. It comes back pinned.
struct ClosedTab {
    path: PathBuf,
    caret: usize,
    scroll: ScrollPos,
}

struct App {
    tabs: Vec<Tab>,
    active: usize,
    /// Front is the active tab once Ctrl is released. While Ctrl is held,
    /// [`Self::mru_at`] selects an entry and this order stays put. A click,
    /// an open, or Alt+1 moves that tab to the front instead.
    mru: Vec<usize>,
    /// Index into [`Self::mru`] while Ctrl+Tab is held. `None` once the
    /// walk has settled.
    mru_at: Option<usize>,
    /// The next tab's egui-id salt. The first tab is 1.
    next_tab_id: u64,
    /// Epoch of the active document after the last open or tab switch.
    /// An edit moves it, which pins a preview tab.
    doc_epoch: u64,
    /// The click that opened a tab focuses the sidebar for that pass.
    /// The next frame puts focus on the opened tab's pane.
    refocus_pane: bool,
    /// Kept so a tab opened later can wake its parse worker and take focus.
    ctx: egui::Context,
    /// One image decoder for every live view. A picture used by two
    /// documents is decoded once.
    images: Option<inkmark_view::ImageCache>,
    mode: Mode,
    /// The last thing that failed (open, save, a dialog), until dismissed.
    error: Option<String>,
    /// A pane's explanation for a key that did nothing, shown for a moment.
    hint: Option<(String, Instant)>,
    /// Where followed links were clicked, most recent last (Alt+Left).
    back: Vec<Place>,
    /// Places gone back from, most recent last (Alt+Right).
    forward: Vec<Place>,
    /// A history change waiting on the tab an open landed in.
    pending_history: Option<PendingHistory>,
    /// A caret placement waiting on the tab an open landed in.
    pending_jump: Option<PendingJump>,
    /// Tests record URLs here instead of starting a browser.
    #[cfg(test)]
    opened_urls: Vec<String>,
    dialog: Option<Receiver<DialogResult>>,
    export_task: Option<Receiver<Result<ExportDone, String>>>,
    print_task: Option<Receiver<(u64, print::PrintOutcome)>>,
    print_fallback: Option<PrintFallback>,
    saves: SaveQueue,
    confirm: Option<Confirm>,
    after_save: AfterSave,
    close_allowed: bool,
    /// Whether the window had keyboard focus last frame.
    focused: Option<bool>,
    /// Last `alive` line in the session log.
    last_beat: Instant,
    started: Instant,
    /// Set from `INKMARK_E2E_QUIT_AFTER`. Absent in normal use.
    quit_after: Option<Duration>,
    /// A close request was already written to the session log.
    logged_close: bool,
    /// `sending close` was already written.
    logged_send: bool,
    next_disk_check: Instant,
    title: String,
    measure: Option<measure::Measure>,
    recent: recent::Recent,
    recovery_dir: Option<PathBuf>,
    /// The recent-files dialog is open, with this entry selected. The empty
    /// window draws its list in the pane and leaves this `None`.
    recent_list: Option<usize>,
    /// Which recent file the empty pane has selected.
    empty_recent: usize,
    browser: FileBrowser,
    sidebar: sidebar::Sidebar,
    /// Mode, minimaps, the split, the outline width, and zoom, restored on open.
    layout: layout::Layout,
    /// Deferred layout write after a continuous zoom gesture (pinch or Ctrl+scroll).
    zoom_save_due: Option<Instant>,
    /// `$XDG_STATE_HOME/inkmark/tabs`, beside the layout file.
    session_store: Option<PathBuf>,
    /// The session file as last written, or as it was when we left it alone.
    session_saved: String,
    /// This window's tabs are the session. A folder launch leaves this
    /// false so browsing does not wipe the tabs saved by the last window.
    session_adopted: bool,
    /// A restore is opening tabs. Writes wait until that list is finished.
    session_quiet: bool,
    /// Still on disk, but not opened: unreadable, or not UTF-8. Missing
    /// paths are not kept. These stay in the session file so the next
    /// launch can try again.
    session_unopened: Vec<session_tabs::StoredTab>,
    /// Closed tabs, oldest first. Ctrl+Shift+T takes from the back.
    closed: VecDeque<ClosedTab>,
    /// Drawn outline width where the current drag began.
    outline_drag_from: Option<f32>,
    /// Drawn split position where the current drag began.
    split_drag_from: Option<f32>,
    /// Asks for a name, then creates the file and opens it.
    new_file: Option<NewFilePrompt>,
    /// Asks for a name, then creates the folder and selects it.
    new_folder: Option<NewFilePrompt>,
    /// Ctrl+/ and F1. The chords in effect, grouped, filtered by `keys_query`.
    show_keys: bool,
    /// The overlay's filter. Cleared each time the overlay opens.
    keys_query: String,
    /// The key list or the syntax cheatsheet had the keyboard last frame.
    /// The frame one of them closes still has the modal layer, so the pane
    /// surrenders focus while it draws and has to be focused again afterwards.
    keys_return_focus: bool,
    /// Ask the filter for focus once, on the frame the overlay opens.
    /// Asking again each frame interrupts IME composition.
    keys_focus_filter: bool,
    /// The pane was given focus last frame, before its arrow lock could
    /// stick. This frame the pane's own lock applies, and an arrow must
    /// not move egui's focus away from it.
    keys_arm_lock: bool,
    /// A pointer click inside the palette modal closed it on the same frame
    /// the modal still painted, so wait one frame for the modal layer to clear
    /// before restoring editor focus.
    keys_defer_focus: bool,
    /// Ctrl+Shift+/. The Markdown syntax cheatsheet.
    show_syntax: bool,
    /// Rows for the cheatsheet. Drawn only while `show_syntax` is set.
    syntax: Cheatsheet,
    /// Ctrl+Shift+P (commands) and Ctrl+Shift+K (quick switcher for files and `#headings`).
    palette: Palette,
    /// Asks for a new name for this file or folder.
    rename: Option<RenamePrompt>,
    /// Asks before moving this file or folder to the trash.
    trash_confirm: Option<PathBuf>,
    /// Where Move to Trash sends things; tests use their own.
    trash: Box<dyn Trash>,
    /// The desktop's colors, followed live (fixed in tests).
    os_theme: os_theme::OsTheme,
    /// The font database both panes share, for applying font settings.
    fonts: inkmark_text::SharedFonts,
    /// config.toml and fontconfig's file, watched for font changes (none
    /// in tests), with their last modification times.
    font_files: Vec<Option<PathBuf>>,
    font_stamps: Vec<Option<std::time::SystemTime>>,
    /// The last config.toml that read cleanly, kept through a bad read.
    settings: config::Settings,
    /// Shortcuts for the window, the sidebar and both panes.
    keys: keys::KeyMap,
    /// The find bar is showing. The query itself is on the active tab, so
    /// F3 still repeats it after the bar closes.
    find_open: bool,
    /// Ctrl+G. Closed, it keeps nothing: the next open starts empty.
    goto: GoToLine,
    /// Ctrl+Shift+F. File names, then matches inside those files.
    search: FolderSearch,
    /// Heading rows for the outline, rebuilt when the parse revision changes.
    outline: outline::Outline,
    /// The error banner text the settings put up, to take down once fixed.
    settings_error: Option<String>,
    /// The error banner text crash recovery put up, to take down once a write succeeds.
    recovery_error: Option<String>,
    /// A dialog took keyboard focus from the panes last frame.
    modal_was_open: bool,
    /// Tests receive the dialog kind instead of opening a portal window.
    #[cfg(test)]
    dialog_hook: Option<mpsc::Sender<DialogKind>>,
    #[cfg(test)]
    print_hook: Option<PrintHook>,
}

/// Caret offsets that still land on a character of `doc`.
fn clamp_selection(selection: Selection, doc: &Document) -> Selection {
    Selection {
        anchor: clamp_offset(doc, selection.anchor),
        head: clamp_offset(doc, selection.head),
    }
}

fn clamp_offset(doc: &Document, offset: usize) -> usize {
    doc.floor_char_boundary(offset)
}

/// The caret and the scroll of the pane that has the keyboard.
fn tab_place(tab: &Tab) -> (usize, ScrollPos) {
    let caret = tab.selection().head;
    let scroll = match (&tab.kind, tab.focus) {
        (TabKind::Markdown { parse, live }, Pane::Live) => {
            live.scroll_pos(&tab.doc, parse.output())
        }
        _ => tab.code.scroll_pos(),
    };
    (caret, scroll)
}

fn clamp_scroll(pos: ScrollPos, lines: usize) -> ScrollPos {
    if lines == 0 || pos.line >= lines {
        ScrollPos {
            line: lines.saturating_sub(1),
            frac: 0.0,
        }
    } else {
        ScrollPos {
            line: pos.line,
            frac: pos.frac.clamp(0.0, 1.0),
        }
    }
}

impl App {
    fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn new(ctx: &egui::Context, launch: Launch, explicit_args: bool) -> Self {
        let mut app = Self::with_launch(ctx, launch, explicit_args, recent::Recent::load());
        app.font_files = vec![config::config_path(), config::fontconfig_path()];
        app.apply_settings_startup();
        app
    }

    #[cfg(test)]
    fn with_recent(
        ctx: &egui::Context,
        paths: impl IntoIterator<Item = PathBuf>,
        recent: recent::Recent,
    ) -> Self {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let launch = choose_root(&paths, &cwd).expect("test launch arguments");
        Self::with_launch(ctx, launch, !paths.is_empty(), recent)
    }

    fn with_launch(
        ctx: &egui::Context,
        launch: Launch,
        explicit_args: bool,
        recent: recent::Recent,
    ) -> Self {
        install_ui_font(ctx);
        // A discrete Wayland notch arrives as one line unit. egui turns that
        // into 40 points, about one code row, so the wheel appears to step
        // a single line. Five rows is one notch.
        ctx.options_mut(|options| {
            options.input_options.line_scroll_speed = (CODE_SIZE * CODE_LINE).round() * 5.0;
            options.zoom_with_keyboard = false;
        });
        // One font database and glyph atlas for both panes.
        let fonts = Fonts::shared(ctx);
        let root = match &launch {
            Launch::Files { root, .. } | Launch::Folder { root } => root.clone(),
        };
        let state_dir = recent
            .store_path()
            .and_then(|store| store.parent().map(Path::to_path_buf));
        let sidebar_store = state_dir.as_ref().map(|dir| dir.join("sidebar"));
        let layout_store = state_dir.as_ref().map(|dir| dir.join("layout"));
        let session_store = state_dir.as_ref().map(|dir| dir.join("tabs"));
        let recovery_dir = state_dir.as_ref().map(|dir| dir.join("recovery"));
        let session_saved = session_store
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        let layout = layout::Layout::load(layout_store);
        // Write `options.zoom_factor` directly before the first pass so egui
        // keeps the first real window `screen_rect` instead of scaling the
        // default 10000x10000 placeholder rect through `new_zoom_factor`.
        ctx.options_mut(|options| {
            options.zoom_factor = layout.zoom;
        });
        let mode = layout.mode;
        let code_minimap = layout.code_minimap;
        let live_minimap = layout.live_minimap;
        let search_ctx = ctx.clone();
        let palette_ctx = ctx.clone();
        let parse_ctx = ctx.clone();
        let diff_ctx = ctx.clone();
        let initial_doc = Document::default();
        let mut app = Self {
            tabs: vec![Tab {
                id: 1,
                doc_gen: 0,
                changes: DiffState::new(&initial_doc, move || diff_ctx.request_repaint()),
                kind: TabKind::Markdown {
                    // GitHub Flavored Markdown; PulldownParser is plain CommonMark.
                    parse: Box::new(ParseState::new(
                        Arc::new(GfmParser),
                        &initial_doc,
                        move || parse_ctx.request_repaint(),
                    )),
                    live: Box::new(LiveView::with_fonts(
                        fonts.clone(),
                        egui::Id::unique(("live_view", 1u64)),
                    )),
                },
                doc: initial_doc,
                code: CodeView::with_fonts(fonts.clone(), egui::Id::unique(("code_view", 1u64))),
                // Live-only must be the focus before the first restore.
                // Focusing the code pane from here switches the mode to
                // code and writes that into the layout file.
                focus: if mode == Mode::Live {
                    Pane::Live
                } else {
                    Pane::Code
                },
                banner: None,
                disk: None,
                failed_reload_stamp: None,
                find: FindState::default(),
                preview: false,
                recovery: None,
                recovery_epoch: 0,
                dirty_seen_epoch: 0,
                autosave: AutosaveState::Idle,
                acknowledged_missing: false,
                recovery_due: None,
                recovery_first_dirty: None,
                recovery_id: None,
                recovery_path: None,
            }],
            active: 0,
            mru: vec![0],
            mru_at: None,
            next_tab_id: 2,
            doc_epoch: 0,
            refocus_pane: false,
            ctx: ctx.clone(),
            images: None,
            mode,
            error: None,
            hint: None,
            back: Vec::new(),
            forward: Vec::new(),
            pending_history: None,
            pending_jump: None,
            #[cfg(test)]
            opened_urls: Vec::new(),
            dialog: None,
            export_task: None,
            print_task: None,
            print_fallback: None,
            saves: SaveQueue::new(ctx.clone()),
            confirm: None,
            after_save: AfterSave::default(),
            close_allowed: false,
            focused: None,
            last_beat: Instant::now(),
            started: Instant::now(),
            quit_after: session::quit_after(),
            logged_close: false,
            logged_send: false,
            next_disk_check: Instant::now() + DISK_CHECK_INTERVAL,
            title: String::new(),
            measure: None,
            recent,
            recovery_dir,
            recent_list: None,
            empty_recent: 0,
            browser: FileBrowser::new(root.clone()),
            sidebar: sidebar::Sidebar::load(sidebar_store),
            layout,
            zoom_save_due: None,
            session_store,
            session_saved,
            session_adopted: false,
            session_quiet: false,
            session_unopened: Vec::new(),
            closed: VecDeque::new(),
            outline_drag_from: None,
            split_drag_from: None,
            new_file: None,
            new_folder: None,
            show_keys: false,
            keys_query: String::new(),
            keys_return_focus: false,
            keys_focus_filter: false,
            keys_arm_lock: false,
            keys_defer_focus: false,
            show_syntax: false,
            syntax: Cheatsheet::new(fonts.clone()),
            palette: Palette::new(move || palette_ctx.request_repaint()),
            rename: None,
            trash_confirm: None,
            trash: Box::new(SystemTrash),
            os_theme: os_theme::OsTheme::unwatched(),
            fonts: fonts.clone(),
            font_files: Vec::new(),
            font_stamps: Vec::new(),
            settings: config::Settings::default(),
            keys: keys::KeyMap::builtin(),
            find_open: false,
            goto: GoToLine::default(),
            search: FolderSearch::new(root, move || search_ctx.request_repaint()),
            outline: outline::Outline::default(),
            settings_error: None,
            recovery_error: None,
            modal_was_open: false,
            #[cfg(test)]
            dialog_hook: None,
            #[cfg(test)]
            print_hook: None,
        };
        // No argument reopens the saved tabs, then offers recent files when
        // that list was empty. Files open beside those tabs. A folder
        // browses that folder with nothing open and leaves the saved tabs
        // for the next launch that asks for them.
        let restore = match &launch {
            Launch::Files { .. } => true,
            Launch::Folder { .. } => !explicit_args,
        };
        if restore {
            app.restore_session();
        }
        // Opening file arguments replaces the blank tab and clears the
        // banner. Keep session and per-file errors distinct so none is lost.
        let mut errors = Vec::new();
        if let Some(earlier) = app.error.take() {
            push_distinct_errors(&mut errors, &earlier);
        }
        let mut first_opened = None;
        if let Launch::Files { files, .. } = &launch {
            for file in files {
                app.error = None;
                if app.open_tab_checked(file.clone(), true).is_ok() {
                    if first_opened.is_none() {
                        first_opened = Some(app.tab().id);
                    }
                } else if let Some(err) = app.error.take() {
                    push_distinct_errors(&mut errors, &err);
                }
            }
        }
        if restore {
            app.restore_recovery();
        }
        if let Some(id) = first_opened
            && let Some(index) = app.tabs.iter().position(|tab| tab.id == id)
        {
            app.activate(index);
        }
        if matches!(launch, Launch::Folder { .. })
            && !explicit_args
            && app.sole_blank_tab()
            && !app.recent.entries().is_empty()
        {
            app.recent_list = Some(0);
        }
        if let Some(later) = app.error.take() {
            push_distinct_errors(&mut errors, &later);
        }
        if !errors.is_empty() {
            app.error = Some(errors.join(". "));
        }
        for tab in &mut app.tabs {
            tab.code.show_minimap = code_minimap;
            if let Some(live) = tab.live_mut() {
                live.show_minimap = live_minimap;
            }
        }
        app.install_keys();
        if !app.tabs.is_empty() {
            if app.mode == Mode::Live && !app.tab().is_plain_text() {
                app.tab_mut().focus = Pane::Live;
                if let Some(live) = app.tab_mut().live_mut() {
                    live.request_focus(ctx);
                }
            } else {
                app.tab_mut().focus = Pane::Code;
                app.tab_mut().code.request_focus(ctx);
            }
        }
        app
    }

    /// Copies the current shortcuts onto the sidebar and every tab's panes.
    fn install_keys(&mut self) {
        let keys = self.keys.clone();
        for tab in &mut self.tabs {
            tab.code.set_keys(keys.clone());
            if let Some(live) = tab.live_mut() {
                live.set_keys(keys.clone());
            }
        }
        self.browser.set_keys(keys);
    }

    /// Focuses the tab that already has `path`, or opens it in a new pinned
    /// tab. The one blank untitled tab a window starts with is replaced, so
    /// launching a file does not leave an empty tab beside it.
    fn request_open(&mut self, path: PathBuf) {
        self.open_tab(path, true);
    }

    #[cfg(test)]
    fn open(&mut self, path: PathBuf) {
        self.open_tab(path, true);
    }

    fn active_config_path(&self) -> Option<PathBuf> {
        self.font_files
            .first()
            .and_then(|p| p.as_deref())
            .map(Path::to_path_buf)
            .or_else(config::config_path)
    }

    fn open_config(&mut self) {
        let Some(path) = self.active_config_path() else {
            self.error = Some("Couldn't determine config.toml location".to_owned());
            return;
        };
        if let Err(err) = config::ensure_config_file(&path) {
            self.error = Some(format!("Couldn't open {}: {err}", path.display()));
            return;
        }
        self.open_tab(path, true);
    }

    /// `pin` keeps the tab. Otherwise the file goes in the one preview tab
    /// (italic title), which the next preview open replaces. A file that is
    /// already open is focused, and a pin request pins that tab.
    fn open_tab(&mut self, path: PathBuf, pin: bool) {
        let _ = self.open_tab_checked(path, pin);
    }

    fn open_tab_checked(&mut self, path: PathBuf, pin: bool) -> Result<(), OpenError> {
        self.pin_edited_preview();
        let was_quiet = self.session_quiet;
        self.session_quiet = true;
        let result = self.open_tab_now(&path, pin);
        self.session_quiet = was_quiet;
        match result {
            Ok(changed) => {
                if changed {
                    self.touch_session();
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Opens `path`. `Ok(true)` when a tab was added, replaced, focused, or pinned.
    fn open_tab_now(&mut self, path: &Path, pin: bool) -> Result<bool, OpenError> {
        if let Some(index) = self.tab_index(path) {
            self.recent.add(path);
            if pin {
                self.tabs[index].preview = false;
            }
            self.activate(index);
            return Ok(true);
        }
        let read_only = plain_text_read_only_for_path(path) == Some(true);
        let doc = match Document::open(path) {
            Ok(doc) => doc,
            Err(OpenError::Io(e)) if !read_only && e.kind() == std::io::ErrorKind::NotFound => {
                let mut doc = Document::default();
                doc.set_path(path);
                doc
            }
            Err(e) => {
                self.error = Some(format!("Couldn't open {}: {e}", path.display()));
                return Err(e);
            }
        };
        // Only files that opened (or are deliberately new) are remembered.
        self.recent.add(path);
        if !pin && let Some(index) = self.tabs.iter().position(|tab| tab.preview) {
            // An edit pins a preview, and so does an unanswered disk or recovery alert.
            // Replacing the slot would drop the only buffer of a missing file.
            if self.tabs[index].doc.is_dirty()
                || self.tabs[index].disk.is_some()
                || self.tabs[index].recovery.is_some()
                || self.saves.is_saving(self.tabs[index].id)
            {
                self.tabs[index].preview = false;
            } else {
                self.activate(index);
                self.replace_document(doc, BaselinePolicy::Reset);
                self.tabs[self.active].preview = true;
                self.check_recovery_for_tab(self.active);
                self.focus_active();
                return Ok(true);
            }
        }
        if self.sole_blank_tab() {
            self.replace_document(doc, BaselinePolicy::Reset);
            self.tabs[self.active].preview = !pin;
            self.note_mru(self.active);
            self.check_recovery_for_tab(self.active);
            self.focus_active();
        } else {
            self.push_tab(doc);
            if !pin {
                self.tabs[self.active].preview = true;
            }
            self.check_recovery_for_tab(self.active);
        }
        Ok(true)
    }

    /// The window's starting document: nothing saved, nothing typed.
    fn sole_blank_tab(&self) -> bool {
        match self.tabs.as_slice() {
            [tab] => {
                tab.doc.path().is_none()
                    && !tab.doc.is_dirty()
                    && tab.doc.is_empty()
                    && !self.saves.is_saving(tab.id)
            }
            _ => false,
        }
    }

    /// The tab whose file is `path`, counting two spellings of one file
    /// (`notes/a.md` and `notes/sub/../a.md`) as the same tab.
    fn tab_index(&self, path: &Path) -> Option<usize> {
        self.tabs.iter().position(|tab| {
            tab.doc.path().is_some_and(|open| same_file(open, path))
                || self.saves.is_saving_path(tab.id, path)
        })
    }

    fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let switched = index != self.active;
        if switched {
            self.pin_edited_preview();
        }
        self.active = index;
        self.note_mru(index);
        self.reveal_disk();
        self.focus_active();
        if switched {
            self.remember_epoch();
            self.remember_session();
        }
    }

    /// The active document's epoch, so a later edit can pin a preview.
    fn remember_epoch(&mut self) {
        self.doc_epoch = self
            .tabs
            .get(self.active)
            .map(|tab| tab.doc.epoch())
            .unwrap_or(0);
    }

    /// An edit since the last open or tab switch pins the preview tab.
    fn pin_edited_preview(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if tab.preview && tab.doc.epoch() != self.doc_epoch {
            self.tabs[self.active].preview = false;
            self.remember_session();
        }
    }

    /// A middle click asked to pin, and the destination is this document.
    fn pin_if(&mut self, pin: bool) {
        if pin && self.tabs.get(self.active).is_some_and(|tab| tab.preview) {
            self.tab_mut().preview = false;
            self.remember_session();
        }
    }

    /// The on-screen tab shows a recovery or disk banner it picked up in the background.
    fn reveal_disk(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        if self.tab().recovery.is_some() {
            self.tab_mut().banner = Some(Banner::Recovery);
        } else if let Some(mark) = self.tab().disk {
            self.tab_mut().banner = Some(mark);
        }
    }

    /// Moves `index` to the front of the MRU list and ends a Ctrl+Tab walk.
    fn note_mru(&mut self, index: usize) {
        self.mru_at = None;
        self.mru.retain(|slot| *slot != index);
        self.mru.insert(0, index);
    }

    /// Ctrl+Tab walks most-recently-used order. The list stays put while
    /// Ctrl is held, so a second press walks further. `note_mru` here would
    /// undo that and only ever toggle the last two tabs.
    fn cycle_mru(&mut self, forward: bool) {
        if self.mru.len() < 2 {
            return;
        }
        let n = self.mru.len();
        let cursor = self.mru_at.unwrap_or(0);
        let next = if forward {
            (cursor + 1) % n
        } else {
            (cursor + n - 1) % n
        };
        let index = self.mru[next];
        let leaving = self.active;
        if index != leaving {
            // The tab we leave keeps a pin if this frame edited it.
            // Remembering the landed tab stops the frame-end check from
            // pinning a preview that was only switched to.
            self.pin_edited_preview();
        }
        self.mru_at = Some(next);
        self.active = index;
        self.reveal_disk();
        self.focus_active();
        if index != leaving {
            self.remember_epoch();
        }
    }

    /// Ctrl went up: the tab on screen becomes the most recent.
    fn end_mru_walk(&mut self) {
        let Some(at) = self.mru_at.take() else {
            return;
        };
        let Some(&index) = self.mru.get(at) else {
            return;
        };
        self.note_mru(index);
        self.remember_session();
    }

    /// Ctrl+PgUp / Ctrl+PgDn. `delta` is in strip order, and it wraps.
    fn move_tab(&mut self, delta: isize) {
        let n = self.tabs.len();
        if n < 2 {
            return;
        }
        let next = (self.active as isize + delta).rem_euclid(n as isize) as usize;
        self.activate(next);
    }

    /// Alt+1 through Alt+9. A tab that is not open is left alone.
    fn jump_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.activate(index);
        }
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tab_has_unsaved_edits(index) {
            if index != self.active {
                self.activate(index);
            }
            let id = self.tabs[index].id;
            self.confirm = Some(Confirm::CloseTab(id));
            return;
        }
        let id = self.tabs[index].id;
        if self.saves.is_saving(id) {
            self.after_save.defer_tab(id);
            return;
        }
        self.remove_tab(index);
    }

    fn index_of_tab(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    /// Drops the tab. The last one leaves the window open. Recent files are
    /// drawn in the empty pane, not as a dialog, so the sidebar still gets clicks.
    fn remove_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let had_path = self.tabs[index].doc.path().is_some();
        self.note_closed(index);
        let shown = self.tabs.get(self.active).map(|tab| tab.id);
        let id = self.tabs[index].id;
        self.after_save.cancel_tab(id);
        self.forget_tab_images(id);
        self.tabs.remove(index);
        self.mru.retain(|slot| *slot != index);
        for slot in &mut self.mru {
            if *slot > index {
                *slot -= 1;
            }
        }
        self.mru_at = None;
        if self.tabs.is_empty() {
            self.active = 0;
            self.mru.clear();
            self.doc_epoch = 0;
            self.confirm = None;
            self.after_save.tabs.clear();
            self.find_open = false;
            self.goto.close();
            self.recent_list = None;
            self.empty_recent = 0;
        } else {
            self.active = self.mru[0];
            // The closed tab is already gone. Remember the landed document
            // when it is a different tab, and do not pin it: that would compare
            // its epoch with the tab we just left. Closing a background tab
            // keeps the same document, so an edit in this frame can still pin it.
            if self.tabs.get(self.active).map(|tab| tab.id) != shown {
                self.remember_epoch();
            }
            self.reveal_disk();
            self.focus_active();
        }
        // A blank tab was never in the session. Closing it must not adopt
        // the file and erase the tabs a folder launch left untouched.
        if had_path {
            self.touch_session();
        } else {
            self.remember_session();
        }
    }

    /// Remembers a closed file so Ctrl+Shift+T can open it again. A tab
    /// with no path has nothing on disk to reopen.
    fn note_closed(&mut self, index: usize) {
        let Some(path) = self.tabs[index].doc.path().map(Path::to_path_buf) else {
            return;
        };
        let (caret, scroll) = tab_place(&self.tabs[index]);
        self.closed.push_back(ClosedTab {
            path,
            caret,
            scroll,
        });
        while self.closed.len() > CLOSED_TABS {
            self.closed.pop_front();
        }
    }

    /// Opens the most recently closed file that is still on disk. A missing
    /// file is skipped. The reopened tab is pinned, so it does not replace
    /// the preview that is open now.
    fn reopen_closed(&mut self) {
        while let Some(closed) = self.closed.pop_back() {
            if !closed.path.is_file() {
                continue;
            }
            let was_quiet = self.session_quiet;
            self.session_quiet = true;
            let opened = self.reopen_one(&closed);
            self.session_quiet = was_quiet;
            if opened {
                self.touch_session();
                return;
            }
            self.closed.push_back(closed);
            return;
        }
    }

    fn reopen_one(&mut self, closed: &ClosedTab) -> bool {
        if self.tab_index(&closed.path).is_none()
            && !matches!(self.open_existing(&closed.path, true), ExistingOpen::Opened)
        {
            return false;
        }
        let Some(index) = self.tab_index(&closed.path) else {
            return false;
        };
        self.place_in_tab(index, closed.caret, closed.scroll);
        self.tabs[index].preview = false;
        self.activate(index);
        true
    }

    /// Opens a file that is already on disk. A missing path is not created.
    /// `remember_recent` is false while restoring, so a launch does not
    /// reshuffle the recent-files list. A file that is there but cannot be
    /// read is `ExistingOpen::Failed`, and the caller decides whether to
    /// keep it in the session.
    fn open_existing(&mut self, path: &Path, remember_recent: bool) -> ExistingOpen {
        if let Some(index) = self.tab_index(path) {
            self.forget_unopened(path);
            self.activate(index);
            return ExistingOpen::Opened;
        }
        let doc = match Document::open(path) {
            Ok(doc) => doc,
            Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return ExistingOpen::Missing;
            }
            Err(e) => {
                let message = format!("Couldn't open {}: {e}", path.display());
                self.error = Some(message.clone());
                return ExistingOpen::Failed(message);
            }
        };
        self.forget_unopened(path);
        if remember_recent {
            self.recent.add(path);
        }
        if self.sole_blank_tab() {
            self.replace_document(doc, BaselinePolicy::Reset);
            self.tabs[self.active].preview = false;
            self.note_mru(self.active);
            self.check_recovery_for_tab(self.active);
            self.focus_active();
        } else {
            self.push_tab(doc);
            self.check_recovery_for_tab(self.active);
        }
        ExistingOpen::Opened
    }

    /// `path` opened, so a failed restore of it must not be written again.
    fn forget_unopened(&mut self, path: &Path) {
        self.session_unopened
            .retain(|kept| !same_file(&kept.path, path));
    }

    /// Puts the caret and the scroll back without scrolling to the caret.
    /// A reveal would drop the scroll position.
    fn place_in_tab(&mut self, index: usize, caret: usize, scroll: ScrollPos) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let caret = clamp_offset(&tab.doc, caret);
        let scroll = clamp_scroll(scroll, tab.doc.line_count());
        let selection = Selection::caret(caret);
        tab.code.mirror_selection(selection);
        tab.code.set_scroll_pos(scroll);
        if let TabKind::Markdown { parse, live } = &mut tab.kind {
            live.mirror_selection(selection);
            live.set_scroll_pos(&tab.doc, parse.output(), scroll);
        }
    }

    /// No file argument, or a file argument: put the saved tabs back.
    /// A missing file is skipped. A file that is there but cannot be read
    /// stays in the list, and the error is shown. A store that is not a
    /// session is left as it is.
    fn restore_session(&mut self) {
        let Some(path) = self.session_store.clone() else {
            return;
        };
        let Some(session) = session_tabs::load(&path) else {
            return;
        };
        self.session_quiet = true;
        let mut slots = Vec::with_capacity(session.tabs.len());
        let mut failed = Vec::new();
        for stored in &session.tabs {
            if !stored.path.is_file() {
                slots.push(None);
                continue;
            }
            if self.tab_index(&stored.path).is_none() {
                match self.open_existing(&stored.path, false) {
                    ExistingOpen::Opened => {}
                    ExistingOpen::Missing => {
                        slots.push(None);
                        continue;
                    }
                    ExistingOpen::Failed(message) => {
                        // A later tab's open clears `error`. Hold the message
                        // and the path: a missing file is the only one dropped.
                        failed.push(message);
                        self.session_unopened.push(stored.clone());
                        slots.push(None);
                        continue;
                    }
                }
            }
            let Some(index) = self.tab_index(&stored.path) else {
                slots.push(None);
                continue;
            };
            self.place_in_tab(
                index,
                stored.caret,
                ScrollPos {
                    line: stored.scroll_line,
                    frac: stored.scroll_frac,
                },
            );
            slots.push(Some(index));
        }
        let chosen = slots
            .get(session.active)
            .copied()
            .flatten()
            .or_else(|| {
                let below = session.active.min(slots.len());
                slots[..below].iter().rev().find_map(|slot| *slot)
            })
            .or_else(|| slots.iter().find_map(|slot| *slot));
        if let Some(index) = chosen {
            self.activate(index);
        }
        for tab in &mut self.tabs {
            tab.preview = false;
        }
        let preview_at = slots
            .iter()
            .enumerate()
            .find_map(|(i, slot)| {
                let index = (*slot)?;
                (session.tabs.get(i)?.preview && chosen == Some(index)).then_some(index)
            })
            .or_else(|| {
                slots.iter().enumerate().rev().find_map(|(i, slot)| {
                    let index = (*slot)?;
                    session.tabs.get(i)?.preview.then_some(index)
                })
            });
        if let Some(index) = preview_at
            && let Some(tab) = self.tabs.get_mut(index)
        {
            tab.preview = true;
        }
        if !failed.is_empty() {
            self.error = Some(failed.join(". "));
        }
        self.session_quiet = false;
        self.session_adopted = true;
        self.remember_session();
    }

    /// The open files, in strip order, as the session file would store them.
    fn session_snapshot(&self) -> session_tabs::Session {
        let mut tabs = Vec::new();
        let mut active = 0;
        for (index, tab) in self.tabs.iter().enumerate() {
            let Some(path) = tab.doc.path() else {
                continue;
            };
            let path = session_tabs::canonical(path);
            if path.to_str().is_none() {
                continue;
            }
            if index == self.active {
                active = tabs.len();
            }
            let (caret, scroll) = tab_place(tab);
            tabs.push(session_tabs::StoredTab {
                path,
                preview: tab.preview,
                caret,
                scroll_line: scroll.line,
                scroll_frac: scroll.frac,
            });
        }
        for kept in &self.session_unopened {
            let path = session_tabs::canonical(&kept.path);
            if path.to_str().is_none() || !path.is_file() {
                continue;
            }
            if tabs.iter().any(|tab| same_file(&tab.path, &path)) {
                continue;
            }
            tabs.push(session_tabs::StoredTab {
                path,
                preview: kept.preview,
                caret: kept.caret,
                scroll_line: kept.scroll_line,
                scroll_frac: kept.scroll_frac,
            });
        }
        session_tabs::Session { active, tabs }
    }

    /// Writes the session when this window owns it and the text changed.
    fn remember_session(&mut self) {
        if self.session_quiet || !self.session_adopted {
            return;
        }
        let Some(store) = self.session_store.clone() else {
            return;
        };
        let session = self.session_snapshot();
        let text = session_tabs::encode(&session);
        if text == self.session_saved {
            return;
        }
        if session_tabs::save(&store, &session).is_ok() {
            self.session_saved = text;
        }
    }

    /// This window's tabs are now the session.
    fn touch_session(&mut self) {
        if self.session_quiet {
            return;
        }
        self.session_adopted = true;
        self.remember_session();
    }

    /// A dialog that just closed must not leave the recent-files dialog up.
    /// With no document, the pane already shows that list.
    fn show_recent_if_empty(&mut self) {
        if self.tabs.is_empty() {
            self.recent_list = None;
        }
    }

    fn focus_active(&mut self) {
        if self.tabs.is_empty() {
            self.refocus_pane = false;
            return;
        }
        // A sidebar click focuses the tree in the same pass, after this
        // request, so the next frame asks again once that click is over.
        self.refocus_pane = true;
        let pane = self.tab().focus;
        let ctx = self.ctx.clone();
        self.focus_pane(&ctx, pane);
    }

    fn current_live_style(&self) -> (f32, f32, bool) {
        let source = self
            .tabs
            .get(self.active)
            .and_then(Tab::live)
            .or_else(|| self.tabs.iter().find_map(Tab::live));
        if let Some(live) = source {
            (live.font_size, live.line_height, live.show_minimap)
        } else {
            let text_size = self.settings.text_size.unwrap_or(TEXT_SIZE);
            (
                text_size,
                (text_size * TEXT_LINE).round(),
                self.layout.live_minimap,
            )
        }
    }

    fn make_markdown_kind(&self, id: u64, doc: &Document) -> TabKind {
        let (text_size, text_height, live_minimap) = self.current_live_style();
        let mut live =
            LiveView::with_fonts(self.fonts.clone(), egui::Id::unique(("live_view", id)));
        live.font_size = text_size;
        live.line_height = text_height;
        live.show_minimap = live_minimap;
        live.format_tables_on_leave = self.settings.format_tables_on_leave;
        live.set_keys(self.keys.clone());
        let ctx = self.ctx.clone();
        let parse = ParseState::new(Arc::new(GfmParser), doc, move || ctx.request_repaint());
        TabKind::Markdown {
            parse: Box::new(parse),
            live: Box::new(live),
        }
    }

    /// A pinned tab after the ones already open, using the window's current
    /// keys, font size, line height, and minimap flags.
    fn push_tab(&mut self, doc: Document) {
        let plain_text = plain_text_read_only_for_doc(&doc);
        let read_only = plain_text == Some(true);
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let was_empty = self.tabs.is_empty();
        let (code_size, code_height, code_minimap) =
            if let Some(source) = self.tabs.get(self.active) {
                (
                    source.code.font_size,
                    source.code.line_height,
                    source.code.show_minimap,
                )
            } else {
                let code_size = self.settings.code_size.unwrap_or(CODE_SIZE);
                (
                    code_size,
                    (code_size * CODE_LINE).round(),
                    self.layout.code_minimap,
                )
            };
        let mut code =
            CodeView::with_fonts(self.fonts.clone(), egui::Id::unique(("code_view", id)));
        code.font_size = code_size;
        code.line_height = code_height;
        code.show_minimap = code_minimap;
        code.read_only = read_only;
        code.markdown_shortcuts = plain_text.is_none();
        code.syntax_language = plain_text
            .and_then(|_| doc.path())
            .and_then(inkmark_view::syntax::Language::from_path);
        code.set_keys(self.keys.clone());
        let (kind, focus) = match plain_text {
            Some(read_only) => (TabKind::PlainText { read_only }, Pane::Code),
            None => {
                let kind = self.make_markdown_kind(id, &doc);
                let focus = if self.mode == Mode::Live {
                    Pane::Live
                } else {
                    Pane::Code
                };
                (kind, focus)
            }
        };
        let epoch = doc.epoch();
        let diff_ctx = self.ctx.clone();
        let changes = DiffState::new(&doc, move || diff_ctx.request_repaint());
        self.tabs.push(Tab {
            id,
            doc_gen: 0,
            doc,
            code,
            kind,
            changes,
            focus,
            banner: None,
            disk: None,
            failed_reload_stamp: None,
            find: FindState::default(),
            preview: false,
            recovery: None,
            recovery_epoch: epoch,
            dirty_seen_epoch: epoch,
            autosave: AutosaveState::Idle,
            acknowledged_missing: false,
            recovery_due: None,
            recovery_first_dirty: None,
            recovery_id: None,
            recovery_path: None,
        });
        self.active = self.tabs.len() - 1;
        self.note_mru(self.active);
        self.error = None;
        if was_empty {
            self.recent_list = None;
        }
        self.remember_epoch();
        self.focus_active();
    }

    fn sync_tab_kind(&mut self, index: usize) {
        let mut target = plain_text_read_only_for_doc(&self.tabs[index].doc);
        if target == Some(true)
            && (self.tabs[index].doc.is_dirty() || self.tabs[index].recovery.is_some())
        {
            target = Some(false);
        }
        let current = match self.tabs[index].kind {
            TabKind::Markdown { .. } => None,
            TabKind::PlainText { read_only } => Some(read_only),
        };
        let id = self.tabs[index].id;
        let syntax_language = target
            .and_then(|_| self.tabs[index].doc.path())
            .and_then(inkmark_view::syntax::Language::from_path);
        if target == current {
            self.tabs[index].code.read_only = target == Some(true);
            self.tabs[index].code.markdown_shortcuts = target.is_none();
            self.tabs[index].code.syntax_language = syntax_language;
            return;
        }
        match target {
            Some(read_only) => {
                if current.is_none() {
                    self.forget_tab_images(id);
                }
                let tab = &mut self.tabs[index];
                tab.code.read_only = read_only;
                tab.code.markdown_shortcuts = false;
                tab.code.syntax_language = syntax_language;
                tab.kind = TabKind::PlainText { read_only };
                tab.focus = Pane::Code;
            }
            None => {
                let kind = self.make_markdown_kind(id, &self.tabs[index].doc);
                let default_focus = if self.mode == Mode::Live {
                    Pane::Live
                } else {
                    Pane::Code
                };
                let tab = &mut self.tabs[index];
                tab.code.read_only = false;
                tab.code.markdown_shortcuts = true;
                tab.code.syntax_language = None;
                tab.kind = kind;
                tab.focus = default_focus;
            }
        }
        if index == self.active {
            self.focus_active();
        }
    }

    fn replace_document(&mut self, doc: Document, baseline: BaselinePolicy) {
        let active = self.active;
        let id = self.tabs[active].id;
        let was_plain_text = self.tabs[active].is_plain_text();
        self.forget_tab_images(id);
        {
            let tab = &mut self.tabs[active];
            tab.doc_gen = tab.doc_gen.wrapping_add(1);
            tab.doc = doc;
            tab.code.reset();
        }
        self.sync_tab_kind(active);
        let tab = &mut self.tabs[active];
        if !was_plain_text && let TabKind::Markdown { parse, live } = &mut tab.kind {
            live.reset();
            parse.reset(&tab.doc);
        }
        match baseline {
            BaselinePolicy::Reset => tab.changes.reset_baseline(&tab.doc),
            BaselinePolicy::Keep => tab.changes.document_reloaded(&tab.doc),
        }
        tab.banner = None;
        tab.disk = None;
        tab.failed_reload_stamp = None;
        tab.acknowledged_missing = false;
        tab.find.reset_matches();
        tab.clear_recovery(true);
        self.error = None;
        self.remember_epoch();
    }

    /// Re-reads the open file. If it's gone, the buffer is kept (it may be
    /// the only copy left) and the missing-file banner says so.
    fn reload(&mut self) {
        self.flush_saves();
        let Some(path) = self.tab().doc.path().map(|p| p.to_path_buf()) else {
            return;
        };
        match Document::open(&path) {
            Ok(doc) => self.replace_document(doc, BaselinePolicy::Keep),
            Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                self.tab_mut().banner = Some(Banner::DiskMissing);
                self.tab_mut().disk = Some(Banner::DiskMissing);
            }
            Err(e) => {
                self.error = Some(format!("Couldn't reload {}: {e}", path.display()));
            }
        }
    }

    fn save(&mut self) {
        if self.tabs.is_empty() {
            self.after_save.clear();
            return;
        }
        let tab_id = self.tab().id;
        if self.tab().is_read_only() {
            self.after_save.cancel_tab_and_window(tab_id);
            return;
        }
        let doc_gen = self.tab().doc_gen;
        let path = self
            .saves
            .pending_path_for_gen(tab_id, doc_gen)
            .or_else(|| self.tab().doc.path())
            .map(Path::to_path_buf);
        let Some(path) = path else {
            if !self.spawn_dialog(DialogKind::SaveAs(tab_id)) {
                self.after_save.cancel_tab_and_window(tab_id);
                self.show_hint("Close the open file dialog first");
            }
            return;
        };
        // Never overwrite someone else's changes without asking. When our own
        // save to this same file is already in flight, defer the stamp check
        // until that save finishes and check against its receipt stamp before
        // writing this follow-up.
        let conflict_check = if self.saves.is_saving_path(tab_id, &path) {
            ConflictCheck::AfterPriorSave
        } else if self
            .tab()
            .doc
            .path()
            .is_some_and(|open| same_file(open, &path))
        {
            match self.tab().doc.disk_status() {
                Ok(DiskStatus::Modified) => {
                    self.tab_mut().banner = Some(Banner::DiskChanged);
                    self.tab_mut().disk = Some(Banner::DiskChanged);
                    self.after_save.cancel_tab_and_window(tab_id);
                    return;
                }
                Ok(DiskStatus::Unchanged) => self
                    .tab()
                    .doc
                    .disk_stamp()
                    .map_or(ConflictCheck::None, ConflictCheck::ExpectedStamp),
                Ok(DiskStatus::Missing) | Err(_) => ConflictCheck::None,
            }
        } else {
            ConflictCheck::None
        };
        let epoch = self.tab().doc.epoch();
        let snapshot = self.tab_mut().doc.prepare_save_as(path);
        self.saves.enqueue(SaveRequest {
            tab_id,
            doc_gen,
            epoch,
            save_as: false,
            conflict_check,
            snapshot,
        });
    }

    fn save_as(&mut self, path: PathBuf) {
        if self.tabs.is_empty() {
            self.after_save.clear();
            return;
        }
        let tab_id = self.tab().id;
        if self.tab().is_read_only() {
            self.after_save.cancel_tab_and_window(tab_id);
            return;
        }
        // Saving as the open file is a save: don't overwrite changes made
        // by another program without asking.
        let same_open = self
            .tab()
            .doc
            .path()
            .is_some_and(|open| same_file(open, &path));
        let conflict_check = if same_open {
            if self.saves.is_saving_path(tab_id, &path) {
                ConflictCheck::AfterPriorSave
            } else {
                match self.tab().doc.disk_status() {
                    Ok(DiskStatus::Modified) => {
                        self.tab_mut().banner = Some(Banner::DiskChanged);
                        self.tab_mut().disk = Some(Banner::DiskChanged);
                        self.after_save.cancel_tab_and_window(tab_id);
                        return;
                    }
                    Ok(DiskStatus::Unchanged) => self
                        .tab()
                        .doc
                        .disk_stamp()
                        .map_or(ConflictCheck::None, ConflictCheck::ExpectedStamp),
                    Ok(DiskStatus::Missing) | Err(_) => ConflictCheck::None,
                }
            }
        } else {
            ConflictCheck::None
        };
        if self.path_open_elsewhere(&path) {
            self.error = Some(format!(
                "{} is already open in another tab.",
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            ));
            self.after_save.cancel_tab_and_window(tab_id);
            return;
        }
        let doc_gen = self.tab().doc_gen;
        let epoch = self.tab().doc.epoch();
        let snapshot = self.tab_mut().doc.prepare_save_as(path);
        self.saves.enqueue(SaveRequest {
            tab_id,
            doc_gen,
            epoch,
            save_as: true,
            conflict_check,
            snapshot,
        });
    }

    /// Another tab already has `path` open (or is saving to it). The tab being
    /// saved does not count.
    fn path_open_elsewhere(&self, path: &Path) -> bool {
        let except = self.tabs.get(self.active).map(|tab| tab.id);
        self.tabs.iter().any(|tab| {
            Some(tab.id) != except && tab.doc.path().is_some_and(|open| same_file(open, path))
        }) || self
            .saves
            .pending_targets()
            .any(|(tab_id, pending)| Some(tab_id) != except && same_file(pending, path))
    }

    fn poll_saves(&mut self) {
        let outcomes = self.saves.poll();
        for outcome in outcomes {
            self.apply_save_outcome(outcome);
        }
    }

    /// Waits for all in-flight and queued saves to finish and commits their
    /// outcomes. No-op when no saves are pending.
    fn flush_saves(&mut self) {
        let outcomes = self.saves.flush();
        for outcome in outcomes {
            self.apply_save_outcome(outcome);
        }
    }

    fn apply_save_outcome(&mut self, outcome: SaveOutcome) {
        let index = self
            .index_of_tab(outcome.tab_id)
            .filter(|&i| self.tabs[i].doc_gen == outcome.doc_gen);
        match outcome.result {
            SaveResult::Saved { receipt, rope } => {
                let mut saved_config = false;
                if let Some(index) = index {
                    let tab = &mut self.tabs[index];
                    let old_path = tab.doc.path().map(Path::to_path_buf);
                    tab.doc.commit_save(receipt);
                    if tab.doc.is_dirty() {
                        tab.changes.set_baseline(rope, &tab.doc);
                    } else {
                        tab.changes.reset_baseline(&tab.doc);
                    }
                    tab.banner = None;
                    tab.disk = None;
                    tab.failed_reload_stamp = None;
                    tab.acknowledged_missing = false;
                    if !tab.doc.is_dirty() {
                        tab.clear_recovery(true);
                    } else if old_path
                        .as_deref()
                        .is_none_or(|p| !same_file(p, &outcome.path))
                    {
                        if let Some(old_swap) = tab.recovery_path.take() {
                            recovery::remove_swap(&old_swap);
                        }
                        tab.recovery_id = None;
                        tab.dirty_seen_epoch = tab.doc.epoch().wrapping_sub(1);
                    }
                    self.sync_tab_kind(index);
                    if outcome.save_as {
                        self.recent.add(&outcome.path);
                    }
                    saved_config = self
                        .active_config_path()
                        .is_some_and(|cfg| same_file(&outcome.path, &cfg));
                    self.error = None;
                }
                if saved_config {
                    self.apply_settings();
                }
                if index.is_some() {
                    self.touch_session();
                }
                self.advance_after_save(outcome.tab_id);
            }
            SaveResult::DiskChanged => {
                if let Some(index) = index {
                    self.tabs[index].disk = Some(Banner::DiskChanged);
                    if index == self.active && self.tabs[index].recovery.is_none() {
                        self.tabs[index].banner = Some(Banner::DiskChanged);
                    }
                    self.tabs[index].autosave = AutosaveState::Idle;
                }
                self.after_save.cancel_tab_and_window(outcome.tab_id);
            }
            SaveResult::DiskMissing => {
                if let Some(index) = index {
                    self.tabs[index].disk = Some(Banner::DiskMissing);
                    self.tabs[index].failed_reload_stamp = None;
                    if index == self.active && self.tabs[index].recovery.is_none() {
                        self.tabs[index].banner = Some(Banner::DiskMissing);
                    }
                    self.tabs[index].autosave = AutosaveState::Idle;
                }
                self.after_save.cancel_tab_and_window(outcome.tab_id);
            }
            SaveResult::Err(e) => {
                if let Some(index) = index {
                    let tab = &mut self.tabs[index];
                    let same_target = !outcome.save_as
                        && tab.doc.path().is_some_and(|p| same_file(p, &outcome.path));
                    if same_target && tab.doc.epoch() == outcome.epoch {
                        tab.autosave = AutosaveState::Attempted {
                            epoch: outcome.epoch,
                        };
                    }
                }
                self.error = Some(if outcome.save_as {
                    format!("Couldn't save {}: {e}", outcome.path.display())
                } else {
                    format!("Couldn't save: {e}")
                });
                // Clear only this tab's deferred close and any window-close
                // wait (a window close must not drop unsaved work); unrelated
                // tabs' deferred closes keep waiting on their own saves.
                self.after_save.cancel_tab_and_window(outcome.tab_id);
            }
        }
    }

    fn advance_after_save(&mut self, finished_tab_id: u64) {
        if self.after_save.tabs.contains(&finished_tab_id) && !self.saves.is_saving(finished_tab_id)
        {
            self.after_save.cancel_tab(finished_tab_id);
            if let Some(index) = self.index_of_tab(finished_tab_id)
                && !self.tabs[index].doc.is_dirty()
            {
                self.remove_tab(index);
            }
        }
        if self.after_save.window {
            if self.saves.has_pending() {
                return;
            }
            if let Some(index) = self.index_of_tab(finished_tab_id)
                && self.tabs[index].doc.is_dirty()
            {
                self.after_save.window = false;
                return;
            }
            if let Some(index) = self.first_unsaved_tab() {
                if index != self.active {
                    self.activate(index);
                }
                self.save();
            } else if self.first_dirty_tab().is_some() {
                self.after_save.window = false;
            } else {
                self.after_save.window = false;
                self.close_allowed = true;
            }
        }
    }

    /// Runs a portal dialog on a thread so the UI keeps drawing. Open, Save
    /// As and Open Folder share one channel; a second dialog waits. Returns
    /// `false` if another dialog is already open.
    fn spawn_dialog(&mut self, kind: DialogKind) -> bool {
        if self.dialog.is_some() {
            return false;
        }
        #[cfg(test)]
        if let Some(hook) = &self.dialog_hook {
            let _ = hook.send(kind.clone());
            return true;
        }
        let (tx, rx) = mpsc::channel();
        let dir = self.tabs.get(self.active).and_then(|tab| {
            tab.doc
                .path()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf())
        });
        let dir = dir.or_else(|| Some(self.browser.root().to_path_buf()));
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new();
            if let Some(dir) = &dir {
                dialog = dialog.set_directory(dir);
            }
            let result = match kind {
                DialogKind::Open => DialogResult::Open(
                    dialog
                        .add_filter("Markdown", inkmark_files::MARKDOWN_EXTENSIONS)
                        .add_filter("Editable Text", inkmark_files::EDITABLE_TEXT_EXTENSIONS)
                        .add_filter("Read-Only Text", inkmark_files::READ_ONLY_TEXT_EXTENSIONS)
                        .add_filter("All Files", &["*"])
                        .pick_file(),
                ),
                DialogKind::SaveAs(id) => DialogResult::SaveAs(
                    id,
                    dialog
                        .add_filter("Markdown", inkmark_files::MARKDOWN_EXTENSIONS)
                        .set_file_name("untitled.md")
                        .save_file(),
                ),
                DialogKind::ExportHtml {
                    tab_id,
                    default_name,
                } => DialogResult::ExportHtml(
                    tab_id,
                    dialog
                        .add_filter("HTML", &["html", "htm"])
                        .set_file_name(&default_name)
                        .save_file(),
                ),
                DialogKind::ExportPdf {
                    tab_id,
                    default_name,
                    open_after,
                } => DialogResult::ExportPdf(
                    tab_id,
                    dialog
                        .add_filter("PDF", &["pdf"])
                        .set_file_name(&default_name)
                        .save_file(),
                    open_after,
                ),
                DialogKind::Folder => DialogResult::Folder(dialog.pick_folder()),
                DialogKind::MoveTo(path) => {
                    let folder = dialog.set_title("Move to…").pick_folder();
                    DialogResult::MoveTo(path, folder)
                }
            };
            let _ = tx.send(result);
        });
        self.dialog = Some(rx);
        true
    }

    fn poll_dialog(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.dialog.take() else { return };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => {
                self.dialog = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            // Edits may have been made while the dialog was up.
            Ok(DialogResult::Open(Some(path))) => self.request_open(path),
            Ok(DialogResult::SaveAs(id, Some(path))) => self.finish_save_as(id, path),
            Ok(DialogResult::ExportHtml(id, Some(path))) => self.finish_export_html(id, path),
            Ok(DialogResult::ExportHtml(_, None)) => {}
            Ok(DialogResult::ExportPdf(id, Some(path), open_after)) => {
                self.finish_export_pdf(id, path, open_after)
            }
            Ok(DialogResult::ExportPdf(_, None, _)) => {}
            Ok(DialogResult::Folder(Some(path))) => {
                self.browser.set_root(path);
                // The picker can be opened while the sidebar is hidden.
                self.sidebar.visible = true;
                self.sidebar.save();
                self.browser.request_focus();
            }
            Ok(DialogResult::Open(None)) => {
                self.after_save.window = false;
            }
            Ok(DialogResult::SaveAs(id, None)) => {
                self.after_save.cancel_tab_and_window(id);
            }
            Ok(DialogResult::MoveTo(path, Some(dir))) => self.move_entry(path, dir),
            Ok(DialogResult::Folder(None) | DialogResult::MoveTo(_, None)) => {}
            Err(TryRecvError::Disconnected) => {
                self.after_save.window = false;
                self.after_save.tabs.retain(|&id| self.saves.is_saving(id));
                self.error = Some("The file dialog failed. Is xdg-desktop-portal running?".into());
            }
        }
    }

    /// Save As finished. The tab that opened the picker may have been
    /// switched away from, or closed, while the dialog was up. A missing
    /// tab writes nothing.
    fn finish_save_as(&mut self, id: u64, path: PathBuf) {
        let Some(index) = self.index_of_tab(id) else {
            self.after_save.cancel_tab_and_window(id);
            return;
        };
        if index != self.active {
            self.activate(index);
        }
        self.save_as(path);
    }

    fn begin_export_html(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        if self.export_task.is_some() {
            self.show_hint("Export already running");
            return;
        }
        if self.tab().is_plain_text() {
            self.show_hint("HTML export is for Markdown files");
            return;
        }
        let default_name = self
            .tab()
            .doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map_or_else(|| "untitled.html".to_owned(), |s| format!("{s}.html"));
        let tab_id = self.tab().id;
        self.spawn_dialog(DialogKind::ExportHtml {
            tab_id,
            default_name,
        });
    }

    fn export_path_conflicts_with_open_tab(&self, path: &Path) -> bool {
        self.tabs
            .iter()
            .any(|t| t.doc.path().is_some_and(|p| same_disk_file(path, p)))
            || self
                .saves
                .pending_targets()
                .any(|(_, p)| same_disk_file(path, p))
    }

    fn finish_export_html(&mut self, id: u64, path: PathBuf) {
        if self.export_task.is_some() {
            self.show_hint("Export already running");
            return;
        }
        let Some(index) = self.index_of_tab(id) else {
            return;
        };
        if self.tabs[index].is_plain_text() {
            return;
        }
        if self.export_path_conflicts_with_open_tab(&path) {
            self.error = Some(format!(
                "{}: refusing to overwrite an open file",
                path.display()
            ));
            return;
        }
        let doc = &self.tabs[index].doc;
        let src = doc.slice(0..doc.len()).into_owned();
        let base_dir = doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let fallback_title = doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("inkmark-export".into())
            .stack_size(32 << 20)
            .spawn(move || {
                use std::io::Write;
                let export_opts = inkmark_export::ExportOptions {
                    base_dir: base_dir.as_deref(),
                    fallback_title: fallback_title.as_deref(),
                    ..Default::default()
                };
                let html = inkmark_export::export_html_document(
                    &src,
                    &export_opts,
                    &inkmark_export::HtmlOptions::default(),
                );
                let result =
                    inkmark_buffer::file::write_atomic(&path, |w| w.write_all(html.as_bytes()))
                        .map(|_| ExportDone {
                            label: path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string()),
                            open_path: None,
                        });
                let _ = tx.send(result.map_err(|err| format!("Export HTML failed: {err}")));
            });
        match spawned {
            Ok(_) => self.export_task = Some(rx),
            Err(err) => self.error = Some(format!("Export HTML failed: {err}")),
        }
    }

    fn begin_export_pdf(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let tab_id = self.tab().id;
        self.begin_export_pdf_for(tab_id, false);
    }

    fn begin_export_pdf_for(&mut self, tab_id: u64, open_after: bool) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        if self.export_task.is_some() {
            self.show_hint("Export already running");
            return false;
        }
        let index = self.index_of_tab(tab_id).unwrap_or(self.active);
        let tab = &self.tabs[index];
        if tab.is_plain_text() {
            self.show_hint("PDF export is for Markdown files");
            return false;
        }
        let default_name = tab
            .doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map_or_else(|| "untitled.pdf".to_owned(), |s| format!("{s}.pdf"));
        let target_id = tab.id;
        self.spawn_dialog(DialogKind::ExportPdf {
            tab_id: target_id,
            default_name,
            open_after,
        })
    }

    fn finish_export_pdf(&mut self, id: u64, path: PathBuf, open_after: bool) {
        if self.export_task.is_some() {
            self.show_hint("Export already running");
            return;
        }
        let Some(index) = self.index_of_tab(id) else {
            return;
        };
        if self.tabs[index].is_plain_text() {
            return;
        }
        if self.export_path_conflicts_with_open_tab(&path) {
            self.error = Some(format!(
                "{}: refusing to overwrite an open file",
                path.display()
            ));
            return;
        }
        let doc = &self.tabs[index].doc;
        let src = doc.slice(0..doc.len()).into_owned();
        let base_dir = doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let fallback_title = doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("inkmark-export".into())
            .stack_size(32 << 20)
            .spawn(move || {
                use std::io::Write;
                let export_opts = inkmark_export::ExportOptions {
                    base_dir: base_dir.as_deref(),
                    fallback_title: fallback_title.as_deref(),
                    ..Default::default()
                };
                let result = inkmark_export::export_pdf(
                    &src,
                    &export_opts,
                    &inkmark_export::PdfOptions::default(),
                )
                .map_err(|err| format!("Export PDF failed: {err}"))
                .and_then(|pdf| {
                    inkmark_buffer::file::write_atomic(&path, |w| w.write_all(&pdf))
                        .map(|_| ExportDone {
                            label: path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string()),
                            open_path: open_after.then(|| path.clone()),
                        })
                        .map_err(|err| format!("Export PDF failed: {err}"))
                });
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => self.export_task = Some(rx),
            Err(err) => self.error = Some(format!("Export PDF failed: {err}")),
        }
    }

    fn poll_export(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.export_task.take() else {
            return;
        };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => {
                self.export_task = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Ok(Ok(ExportDone { label, open_path })) => {
                self.show_hint(format!("Exported {label}"));
                if let Some(path) = open_path {
                    self.open_external(normalized_path(&path));
                }
            }
            Ok(Err(message)) => {
                self.error = Some(message);
            }
            Err(TryRecvError::Disconnected) => {
                self.error = Some("Export failed unexpectedly".to_owned());
            }
        }
    }

    fn begin_print(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        if self.tab().is_plain_text() {
            self.show_hint("Printing is for Markdown files");
            return;
        }
        if self.print_task.is_some() {
            self.show_hint("Print already in progress");
            return;
        }
        self.print_fallback = None;
        let tab = self.tab();
        let tab_id = tab.id;
        let doc = &tab.doc;
        let file_name = doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty());
        let title = match file_name {
            Some(name) => format!("Print {name}"),
            None => "Print".to_owned(),
        };
        let output_basename = doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let base_dir = doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let fallback_title = output_basename.clone();
        let job = print::PrintJob {
            tab_id,
            title,
            output_basename,
            markdown: doc.slice(0..doc.len()).into_owned(),
            base_dir,
            fallback_title,
        };
        let (tx, rx) = mpsc::channel();
        #[cfg(test)]
        if let Some(hook) = self.print_hook.clone() {
            let outcome = hook(&job);
            let _ = tx.send((job.tab_id, outcome));
            self.print_task = Some(rx);
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("inkmark-print".into())
            .stack_size(32 << 20)
            .spawn(move || {
                let outcome = print::print_document(&job);
                let _ = tx.send((job.tab_id, outcome));
            });
        match spawned {
            Ok(_) => self.print_task = Some(rx),
            Err(err) => self.error = Some(format!("Print failed: {err}")),
        }
    }

    fn poll_print(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.print_task.take() else {
            return;
        };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => {
                self.print_task = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Ok((_, print::PrintOutcome::Printed)) => {
                self.show_hint("Sent to printer");
            }
            Ok((_, print::PrintOutcome::Cancelled)) => {}
            Ok((tab_id, print::PrintOutcome::NoBackend { detail })) => {
                self.print_fallback = Some(PrintFallback { tab_id, detail });
            }
            Ok((_, print::PrintOutcome::Failed(message))) => {
                self.error = Some(message);
            }
            Err(TryRecvError::Disconnected) => {
                self.error = Some("Print failed unexpectedly".to_owned());
            }
        }
    }

    fn copy_as_html(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() {
            return;
        }
        if self.tab().is_plain_text() {
            self.show_hint("HTML export is for Markdown files");
            return;
        }
        let doc = &self.tab().doc;
        let src = doc.slice(0..doc.len()).into_owned();
        let base_dir = doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let fallback_title = doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        let export_opts = inkmark_export::ExportOptions {
            base_dir: base_dir.as_deref(),
            fallback_title: fallback_title.as_deref(),
            ..Default::default()
        };
        let html = inkmark_export::export_html_fragment(
            &src,
            &export_opts,
            &inkmark_export::HtmlOptions::default(),
        );
        ctx.copy_text(html);
        self.show_hint("Copied HTML");
    }

    /// Reads config.toml and the system fonts and applies them: config
    /// first, then fontconfig's monospace and sans-serif families.
    fn apply_settings(&mut self) {
        self.font_stamps = config::stamps(&self.font_files);
        let path = self.font_files.first().cloned().flatten();
        self.apply_settings_from(path.as_deref(), config::system_font);
    }

    fn apply_settings_startup(&mut self) {
        self.font_stamps = config::stamps(&self.font_files);
        let path = self.font_files.first().cloned().flatten();
        self.apply_settings_with_theme_init(
            path.as_deref(),
            config::system_font,
            Some((os_theme::EnvTheme::from_env(), os_theme::omarchy_colors())),
        );
    }

    fn apply_settings_from(
        &mut self,
        config_file: Option<&Path>,
        system_font: impl Fn(&str) -> Option<String>,
    ) {
        self.apply_settings_with_theme_init(config_file, system_font, None);
    }

    fn apply_settings_with_theme_init(
        &mut self,
        config_file: Option<&Path>,
        system_font: impl Fn(&str) -> Option<String>,
        follow_init: Option<(Option<os_theme::EnvTheme>, Option<PathBuf>)>,
    ) {
        let mut problems = Vec::new();
        // No file: defaults. A file that can't be read or parsed (perhaps
        // half-written): say so and keep the last good settings.
        let read = match config_file.map(std::fs::read_to_string) {
            None => Ok(None),
            Some(Ok(text)) => config::parse(&text).map(Some),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Some(Err(e)) => Err(e.to_string()),
        };
        let resolved_theme_pref = match read {
            Ok(settings) => {
                self.settings = settings.unwrap_or_default();
                problems.extend(self.settings.theme_problems.iter().cloned());
                problems.extend(self.settings.key_problems.iter().cloned());
                self.keys = self.settings.keys.clone();
                self.install_keys();
                let home = std::env::var_os("HOME").map(PathBuf::from);
                Some(match self.settings.theme.clone() {
                    config::ThemePreference::File(path) => config::ThemePreference::File(
                        config::resolve_theme_path(&path, config_file, home.as_deref()),
                    ),
                    other => other,
                })
            }
            Err(e) => {
                problems.push(format!(
                    "Couldn't read config.toml: {e} (keeping the previous settings)"
                ));
                None
            }
        };
        if let Some((env_override, omarchy)) = follow_init {
            let pref = resolved_theme_pref.unwrap_or(config::ThemePreference::Auto);
            let (os_theme, warnings) =
                os_theme::OsTheme::follow(&self.ctx, env_override, pref, omarchy);
            self.os_theme = os_theme;
            problems.extend(warnings);
        } else if let Some(theme_pref) = resolved_theme_pref {
            problems.extend(self.os_theme.set_preference(&self.ctx, theme_pref));
        }
        let settings = self.settings.clone();
        // A font named in the config that isn't installed falls back to the
        // system's, as if it weren't named.
        let mut missing = Vec::new();
        let mut pick = |configured: Option<&String>, alias: &str| match configured {
            Some(name) if self.fonts.borrow().has_family(name) => Some(name.clone()),
            Some(name) => {
                missing.push(name.clone());
                system_font(alias)
            }
            None => system_font(alias),
        };
        let code = pick(settings.code_font.as_ref(), "monospace");
        let text = pick(settings.text_font.as_ref(), "sans-serif");
        missing.extend(
            self.fonts
                .borrow_mut()
                .set_families(code.as_deref(), text.as_deref()),
        );
        if !missing.is_empty() {
            problems.push(format!(
                "Font not installed: {} (using the system font)",
                missing.join(", ")
            ));
        }
        let code_size = settings.code_size.unwrap_or(CODE_SIZE);
        let text_size = settings.text_size.unwrap_or(TEXT_SIZE);
        let code_height = (code_size * CODE_LINE).round();
        let text_height = (text_size * TEXT_LINE).round();
        for tab in &mut self.tabs {
            tab.code.font_size = code_size;
            tab.code.line_height = code_height;
            if let Some(live) = tab.live_mut() {
                live.font_size = text_size;
                live.line_height = text_height;
                live.format_tables_on_leave = settings.format_tables_on_leave;
            }
            if !settings.autosave {
                tab.autosave = AutosaveState::Idle;
            }
        }
        // Show what's wrong; once nothing is, take down only our own banner.
        if problems.is_empty() {
            if self.error.is_some() && self.error == self.settings_error {
                self.error = None;
            }
            self.settings_error = None;
        } else {
            let message = problems.join(". ");
            self.error = Some(message.clone());
            self.settings_error = Some(message);
        }
    }

    fn check_disk(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if now >= self.next_disk_check {
            self.next_disk_check = now + DISK_CHECK_INTERVAL;
            if !self.font_files.is_empty() && config::stamps(&self.font_files) != self.font_stamps {
                self.apply_settings();
            }
            self.poll_tabs_on_disk();
            // The same wake. A caret or scroll move since the tab list was
            // written lands here, without a timer of its own.
            self.remember_session();
        }
        // The same one-second wake as before. A background tab does not
        // ask for a frame: its parse waits until the tab is shown, and the
        // worker does not call back while the tab is asleep.
        ctx.request_repaint_after(DISK_CHECK_INTERVAL);
    }

    fn can_reload_silently(&self, index: usize) -> bool {
        let tab = &self.tabs[index];
        if tab.doc.is_dirty()
            || tab.is_composing()
            || tab.recovery.is_some()
            || self.saves.is_saving(tab.id)
        {
            return false;
        }
        let read_only = tab.is_read_only();
        if !read_only
            && (self.settings.reload == config::ReloadMode::Ask
                || tab.disk.is_some()
                || !tab.doc.has_disk_stamp())
        {
            return false;
        }
        let Some(path) = tab.doc.path() else {
            return false;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if meta.len() > SILENT_RELOAD_MAX_BYTES {
            return false;
        }
        if let Some(failed) = tab.failed_reload_stamp
            && DiskStamp::of(path).ok() == Some(failed)
        {
            return false;
        }
        true
    }

    fn poll_tabs_on_disk(&mut self) {
        let active = self.active;
        for index in 0..self.tabs.len() {
            if self.saves.is_saving(self.tabs[index].id) {
                continue;
            }
            let status = self.tabs[index].doc.disk_status();
            match status {
                Ok(DiskStatus::Modified) if self.can_reload_silently(index) => {
                    self.reload_silently(index);
                }
                Ok(DiskStatus::Modified) => {
                    self.tabs[index].disk = Some(Banner::DiskChanged);
                    if index == active && self.tabs[index].recovery.is_none() {
                        self.tabs[index].banner = Some(Banner::DiskChanged);
                    }
                }
                Ok(DiskStatus::Missing) => {
                    self.tabs[index].disk = Some(Banner::DiskMissing);
                    self.tabs[index].failed_reload_stamp = None;
                    if index == active && self.tabs[index].recovery.is_none() {
                        self.tabs[index].banner = Some(Banner::DiskMissing);
                    }
                }
                Ok(DiskStatus::Unchanged) => {
                    self.tabs[index].disk = None;
                    self.tabs[index].failed_reload_stamp = None;
                    if matches!(
                        self.tabs[index].banner,
                        Some(Banner::DiskChanged | Banner::DiskMissing)
                    ) {
                        self.tabs[index].banner = None;
                    }
                }
                Err(_) => {}
            }
        }
    }

    fn reload_silently(&mut self, index: usize) {
        let Some(path) = self.tabs[index].doc.path().map(|path| path.to_path_buf()) else {
            return;
        };
        self.forget_tab_images(self.tabs[index].id);
        let (code_sel, live_state, code_scroll, folds) = {
            let tab = &self.tabs[index];
            let live_state = tab
                .markdown()
                .map(|(parse, live)| (live.selection(), live.scroll_pos(&tab.doc, parse.output())));
            (
                tab.code.selection(),
                live_state,
                tab.code.scroll_pos(),
                tab.code.hidden_ranges().to_vec(),
            )
        };
        match Document::open(&path) {
            Ok(doc) => {
                let was_plain_text = self.tabs[index].is_plain_text();
                {
                    let tab = &mut self.tabs[index];
                    tab.doc_gen = tab.doc_gen.wrapping_add(1);
                    tab.doc = doc;
                    tab.code.reset();
                }
                self.sync_tab_kind(index);
                let tab = &mut self.tabs[index];
                if !was_plain_text && let TabKind::Markdown { parse, live } = &mut tab.kind {
                    live.reset();
                    parse.reset(&tab.doc);
                }
                tab.changes.document_reloaded(&tab.doc);
                tab.banner = None;
                tab.disk = None;
                tab.failed_reload_stamp = None;
                tab.acknowledged_missing = false;
                tab.find.reset_matches();
                tab.clear_recovery(true);
                let lines = tab.doc.line_count();
                // mirror, not set_selection: set_selection scrolls to the caret
                // and would throw away the line the view was on.
                tab.code
                    .mirror_selection(clamp_selection(code_sel, &tab.doc));
                tab.code.set_scroll_pos(clamp_scroll(code_scroll, lines));
                if !tab.code.read_only {
                    tab.code.restore_hidden_ranges(&folds, &tab.doc);
                }
                if let (TabKind::Markdown { parse, live }, Some((live_sel, live_scroll))) =
                    (&mut tab.kind, live_state)
                {
                    live.mirror_selection(clamp_selection(live_sel, &tab.doc));
                    let pos = clamp_scroll(live_scroll, lines);
                    live.set_scroll_pos(&tab.doc, parse.output(), pos);
                }
                if index == self.active {
                    self.remember_epoch();
                }
            }
            Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                self.tabs[index].disk = Some(Banner::DiskMissing);
                self.tabs[index].failed_reload_stamp = None;
                if index == self.active {
                    self.tabs[index].banner = Some(Banner::DiskMissing);
                }
            }
            Err(_) => {
                self.tabs[index].disk = Some(Banner::DiskChanged);
                self.tabs[index].failed_reload_stamp = DiskStamp::of(&path).ok();
                if index == self.active {
                    self.tabs[index].banner = Some(Banner::DiskChanged);
                }
            }
        }
    }

    fn set_recovery_error(&mut self, message: String) {
        self.error = Some(message.clone());
        self.recovery_error = Some(message);
    }

    fn clear_recovery_error(&mut self) {
        if self.error.is_some() && self.error == self.recovery_error {
            self.error = None;
        }
        self.recovery_error = None;
    }

    fn can_autosave_tab(&self, index: usize) -> bool {
        let tab = &self.tabs[index];
        self.settings.autosave
            && !tab.is_read_only()
            && tab.doc.is_dirty()
            && tab.doc.path().is_some()
            && !(tab.acknowledged_missing && !tab.doc.has_disk_stamp())
            && tab.disk.is_none()
            && tab.recovery.is_none()
            && !tab.is_composing()
            && self.confirm.is_none()
            && self.dialog.is_none()
    }

    fn sync_dirty_buffers(&mut self, ctx: &egui::Context) {
        self.sync_dirty_buffers_at(ctx, Instant::now());
    }

    fn sync_dirty_buffers_at(&mut self, ctx: &egui::Context, now: Instant) {
        self.observe_dirty_edits(now);
        let autosave_due = self.sync_autosave_at(now);
        let recovery_due = self.flush_due_recovery_at(now);
        let earliest_due = match (autosave_due, recovery_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(due) = earliest_due {
            ctx.request_repaint_after(due.saturating_duration_since(now));
        }
    }

    #[cfg(test)]
    fn sync_recovery_at(&mut self, ctx: &egui::Context, now: Instant) {
        self.sync_dirty_buffers_at(ctx, now);
    }

    fn observe_dirty_edits(&mut self, now: Instant) {
        let has_recovery_dir = self.recovery_dir.is_some();
        for tab in &mut self.tabs {
            if tab.is_read_only() {
                continue;
            }
            if tab.recovery.is_some() {
                if tab.doc.epoch() != tab.dirty_seen_epoch {
                    // User edited the buffer while the Recovery banner was up:
                    // drop the stale banner so Restore cannot overwrite their
                    // edits, keeping the old swap on disk until debounce writes
                    // the new buffer.
                    tab.recovery = None;
                    if matches!(tab.banner, Some(Banner::Recovery)) {
                        tab.banner = tab.disk;
                    }
                } else {
                    tab.autosave = AutosaveState::Idle;
                    continue;
                }
            }
            if !tab.doc.is_dirty() {
                if let Some(path) = tab.recovery_path.take() {
                    recovery::remove_swap(&path);
                }
                tab.recovery_id = None;
                tab.recovery_due = None;
                tab.recovery_first_dirty = None;
                tab.autosave = AutosaveState::Idle;
                let epoch = tab.doc.epoch();
                tab.recovery_epoch = epoch;
                tab.dirty_seen_epoch = epoch;
                continue;
            }
            let epoch = tab.doc.epoch();
            if epoch != tab.dirty_seen_epoch {
                tab.dirty_seen_epoch = epoch;
                if has_recovery_dir {
                    let first_dirty = *tab.recovery_first_dirty.get_or_insert(now);
                    tab.recovery_due = Some(
                        (now + recovery::RECOVERY_DEBOUNCE)
                            .min(first_dirty + recovery::RECOVERY_MAX_INTERVAL),
                    );
                }
            }
        }
    }

    fn sync_autosave_at(&mut self, now: Instant) -> Option<Instant> {
        let mut earliest_due: Option<Instant> = None;
        for index in 0..self.tabs.len() {
            if !self.can_autosave_tab(index) {
                self.tabs[index].autosave = AutosaveState::Idle;
                continue;
            }
            let epoch = self.tabs[index].doc.epoch();
            match self.tabs[index].autosave {
                AutosaveState::Attempted { epoch: tried } if tried == epoch => {}
                AutosaveState::Pending { epoch: armed, due } if armed == epoch => {
                    if now >= due {
                        if !self.saves.is_saving(self.tabs[index].id) {
                            self.enqueue_autosave(index);
                        } else {
                            let retry = now + save::AUTOSAVE_BUSY_RETRY;
                            earliest_due = Some(match earliest_due {
                                Some(prev) => prev.min(retry),
                                None => retry,
                            });
                        }
                    } else {
                        earliest_due = Some(match earliest_due {
                            Some(prev) => prev.min(due),
                            None => due,
                        });
                    }
                }
                _ => {
                    let due = now + save::AUTOSAVE_DEBOUNCE;
                    self.tabs[index].autosave = AutosaveState::Pending { epoch, due };
                    earliest_due = Some(match earliest_due {
                        Some(prev) => prev.min(due),
                        None => due,
                    });
                }
            }
        }
        earliest_due
    }

    fn enqueue_autosave(&mut self, index: usize) {
        let tab_id = self.tabs[index].id;
        if self.saves.is_saving(tab_id) {
            return;
        }
        let Some(path) = self.tabs[index].doc.path().map(Path::to_path_buf) else {
            return;
        };
        let epoch = self.tabs[index].doc.epoch();
        let doc_gen = self.tabs[index].doc_gen;
        let conflict_check = match self.tabs[index].doc.disk_status() {
            Ok(DiskStatus::Modified) => {
                self.tabs[index].disk = Some(Banner::DiskChanged);
                if index == self.active && self.tabs[index].recovery.is_none() {
                    self.tabs[index].banner = Some(Banner::DiskChanged);
                }
                self.tabs[index].autosave = AutosaveState::Idle;
                return;
            }
            Ok(DiskStatus::Missing) => {
                self.tabs[index].disk = Some(Banner::DiskMissing);
                self.tabs[index].failed_reload_stamp = None;
                if index == self.active && self.tabs[index].recovery.is_none() {
                    self.tabs[index].banner = Some(Banner::DiskMissing);
                }
                self.tabs[index].autosave = AutosaveState::Idle;
                return;
            }
            Ok(DiskStatus::Unchanged) => self.tabs[index].doc.disk_stamp().map_or(
                ConflictCheck::ExpectedAbsent,
                ConflictCheck::ExpectedPresent,
            ),
            Err(e) => {
                self.tabs[index].autosave = AutosaveState::Attempted { epoch };
                self.error = Some(format!("Couldn't save {}: {e}", path.display()));
                return;
            }
        };
        let snapshot = self.tabs[index].doc.prepare_save_as(path);
        self.tabs[index].autosave = AutosaveState::Attempted { epoch };
        self.saves.enqueue(SaveRequest {
            tab_id,
            doc_gen,
            epoch,
            save_as: false,
            conflict_check,
            snapshot,
        });
    }

    fn flush_due_recovery_at(&mut self, now: Instant) -> Option<Instant> {
        let dir = self.recovery_dir.clone()?;
        let mut earliest_due: Option<Instant> = None;
        let mut last_error: Option<String> = None;
        let mut any_succeeded = false;
        for tab in &mut self.tabs {
            if tab.is_read_only() || tab.recovery.is_some() || !tab.doc.is_dirty() {
                continue;
            }
            let epoch = tab.doc.epoch();
            if let Some(due) = tab.recovery_due {
                if now >= due {
                    let written = if let Some(doc_path) = tab.doc.path() {
                        recovery::write_file_swap(&dir, doc_path, &tab.doc)
                    } else {
                        let id = tab
                            .recovery_id
                            .get_or_insert_with(recovery::random_hex_128)
                            .clone();
                        recovery::write_untitled_swap(&dir, &id, &tab.doc)
                    };
                    match written {
                        Ok(Some(swap_path)) => {
                            if let Some(old) = &tab.recovery_path
                                && old != &swap_path
                            {
                                recovery::remove_swap(old);
                            }
                            tab.recovery_path = Some(swap_path);
                            tab.recovery_epoch = epoch;
                            tab.recovery_due = None;
                            tab.recovery_first_dirty = None;
                            any_succeeded = true;
                        }
                        Ok(None) => {
                            tab.recovery_due = None;
                            tab.recovery_first_dirty = None;
                            last_error = Some(format!(
                                "Crash recovery skipped for {}: file exceeds 64 MiB",
                                tab.title()
                            ));
                        }
                        Err(e) => {
                            let retry = now + recovery::RECOVERY_RETRY_INTERVAL;
                            tab.recovery_due = Some(retry);
                            earliest_due = Some(match earliest_due {
                                Some(prev) => prev.min(retry),
                                None => retry,
                            });
                            last_error = Some(format!(
                                "Couldn't save recovery copy for {}: {e}",
                                tab.title()
                            ));
                        }
                    }
                } else {
                    earliest_due = Some(match earliest_due {
                        Some(prev) => prev.min(due),
                        None => due,
                    });
                }
            }
        }
        if let Some(err) = last_error {
            self.set_recovery_error(err);
        } else if any_succeeded {
            self.clear_recovery_error();
        }
        earliest_due
    }

    #[cfg(test)]
    fn flush_recovery_now(&mut self) {
        let now = Instant::now();
        for tab in &mut self.tabs {
            if !tab.is_read_only()
                && tab.recovery.is_none()
                && tab.doc.is_dirty()
                && (tab.doc.epoch() != tab.recovery_epoch || tab.recovery_due.is_some())
            {
                tab.dirty_seen_epoch = tab.doc.epoch();
                tab.recovery_due = Some(now);
            }
        }
        let ctx = self.ctx.clone();
        self.sync_recovery_at(&ctx, now);
    }

    fn restore_recovery(&mut self) {
        let Some(dir) = self.recovery_dir.clone() else {
            return;
        };
        let earlier_error = self.error.clone();
        let scan = recovery::scan_recovery_dir(&dir);
        let mut problems: Vec<String> = scan
            .corrupt
            .into_iter()
            .map(|p| format!("Unreadable recovery file: {}", p.display()))
            .collect();
        for entry in scan.entries {
            match &entry.target {
                recovery::SwapTarget::File(path) => {
                    let path = path.clone();
                    if recovery::disk_matches_swap(&path, &entry.body)
                        == recovery::DiskComparison::Matches
                    {
                        recovery::remove_swap(&entry.swap_path);
                        continue;
                    }
                    if let Some(index) = self.tab_index(&path) {
                        if self.tabs[index].recovery.is_none() {
                            self.attach_file_recovery(index, entry);
                        }
                    } else if path.is_file() {
                        match self.open_existing(&path, false) {
                            ExistingOpen::Opened => {
                                if let Some(index) = self.tab_index(&path)
                                    && self.tabs[index].recovery.is_none()
                                {
                                    self.attach_file_recovery(index, entry);
                                }
                            }
                            ExistingOpen::Failed(msg) => {
                                problems.push(format!(
                                    "Couldn't open {} for recovery ({}): {msg}",
                                    path.display(),
                                    entry.swap_path.display()
                                ));
                            }
                            ExistingOpen::Missing => {}
                        }
                    } else {
                        let mut doc = Document::default();
                        doc.set_path(&path);
                        if self.sole_blank_tab() {
                            self.replace_document(doc, BaselinePolicy::Reset);
                            self.note_mru(self.active);
                        } else {
                            self.push_tab(doc);
                        }
                        let index = self.active;
                        self.attach_file_recovery(index, entry);
                    }
                }
                recovery::SwapTarget::Untitled { id } => {
                    let id = id.clone();
                    if entry.body.is_empty() {
                        recovery::remove_swap(&entry.swap_path);
                        continue;
                    }
                    let mut doc = Document::default();
                    if let Err(e) = doc.restore_recovered(entry.body) {
                        problems.push(format!(
                            "Couldn't decode recovery file {}: {e}",
                            entry.swap_path.display()
                        ));
                        continue;
                    }
                    if self.sole_blank_tab() {
                        self.replace_document(doc, BaselinePolicy::Reset);
                        self.note_mru(self.active);
                    } else {
                        self.push_tab(doc);
                    }
                    let index = self.active;
                    let diff_ctx = self.ctx.clone();
                    let tab = &mut self.tabs[index];
                    tab.changes = DiffState::with_baseline(Rope::new(), &tab.doc, move || {
                        diff_ctx.request_repaint()
                    });
                    tab.recovery_id = Some(id);
                    tab.recovery_path = Some(entry.swap_path.clone());
                    tab.recovery = Some(PendingRecovery::Untitled {
                        swap_path: entry.swap_path,
                    });
                    tab.banner = Some(Banner::Recovery);
                    tab.preview = false;
                    let epoch = tab.doc.epoch();
                    tab.recovery_epoch = epoch;
                    tab.dirty_seen_epoch = epoch;
                    tab.autosave = AutosaveState::Idle;
                    tab.recovery_due = None;
                    tab.recovery_first_dirty = None;
                }
            }
        }
        if !problems.is_empty() {
            let msg = problems.join(". ");
            self.error = Some(match earlier_error {
                Some(earlier) if earlier != msg => format!("{earlier}. {msg}"),
                _ => msg,
            });
        } else if self.error.is_none() {
            self.error = earlier_error;
        }
    }

    fn check_recovery_for_tab(&mut self, index: usize) {
        let Some(dir) = self.recovery_dir.clone() else {
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.recovery.is_some() {
            return;
        }
        let Some(path) = tab.doc.path().map(Path::to_path_buf) else {
            return;
        };
        let Some(entry) = recovery::find_file_swap(&dir, &path) else {
            return;
        };
        self.attach_file_recovery(index, entry);
    }

    fn attach_file_recovery(&mut self, index: usize, entry: recovery::SwapEntry) {
        let Some(path) = self.tabs.get(index).and_then(|t| t.doc.path()) else {
            return;
        };
        let missing_on_disk = match recovery::disk_matches_swap(path, &entry.body) {
            recovery::DiskComparison::Matches => {
                recovery::remove_swap(&entry.swap_path);
                return;
            }
            recovery::DiskComparison::Differs => false,
            recovery::DiskComparison::Missing => true,
        };
        let tab = &mut self.tabs[index];
        tab.recovery_path = Some(entry.swap_path.clone());
        tab.recovery = Some(PendingRecovery::File {
            swap_path: entry.swap_path,
            missing_on_disk,
        });
        tab.banner = Some(Banner::Recovery);
        tab.preview = false;
        let epoch = tab.doc.epoch();
        tab.recovery_epoch = epoch;
        tab.dirty_seen_epoch = epoch;
        tab.autosave = AutosaveState::Idle;
        tab.recovery_due = None;
        tab.recovery_first_dirty = None;
        self.sync_tab_kind(index);
    }

    fn restore_active_recovery(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.flush_saves();
        if self.tabs.is_empty() {
            return;
        }
        let Some(PendingRecovery::File { swap_path, .. }) = self.tab().recovery.clone() else {
            return;
        };
        let Some(entry) = recovery::read_swap(&swap_path) else {
            self.error = Some("Couldn't read recovery file.".into());
            return;
        };
        if let Err(e) = self.tab_mut().doc.restore_recovered(entry.body) {
            self.error = Some(format!("Couldn't restore recovery file: {e}"));
            return;
        }
        {
            let tab = self.tab_mut();
            tab.code.reset();
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.reset();
                parse.reset(&tab.doc);
            }
            tab.changes.diff_immediately(&tab.doc);
            tab.find.reset_matches();
            tab.recovery = None;
            tab.banner = None;
            tab.recovery_path = Some(swap_path);
            tab.recovery_due = None;
            tab.recovery_first_dirty = None;
            let epoch = tab.doc.epoch();
            tab.recovery_epoch = epoch;
            tab.dirty_seen_epoch = epoch;
            tab.autosave = AutosaveState::Idle;
        }
        self.remember_epoch();
    }

    fn keep_disk_active_recovery(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.tab_mut().clear_recovery(true);
        self.tab_mut().banner = None;
        let active = self.active;
        self.sync_tab_kind(active);
        self.reveal_disk();
    }

    fn keep_untitled_active_recovery(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let tab = self.tab_mut();
        tab.recovery = None;
        tab.banner = None;
        tab.recovery_due = None;
        tab.recovery_first_dirty = None;
        let epoch = tab.doc.epoch();
        tab.recovery_epoch = epoch;
        tab.dirty_seen_epoch = epoch;
        tab.autosave = AutosaveState::Idle;
    }

    fn discard_active_recovery(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active;
        self.tabs[active].clear_recovery(true);
        self.tabs[active].banner = None;
        self.remove_tab(active);
    }

    fn selection(&self) -> inkmark_buffer::Selection {
        self.tab().selection()
    }

    /// Moves keyboard focus (with the caret and scroll position) to `pane`,
    /// switching away from a single-pane mode that hides it.
    fn focus_pane(&mut self, ctx: &egui::Context, pane: Pane) {
        if self.tabs.is_empty() {
            return;
        }
        if self.tab().is_plain_text() {
            let tab = self.tab_mut();
            tab.focus = Pane::Code;
            tab.code.request_focus(ctx);
            return;
        }
        let mode_before = self.mode;
        let mut mode = self.mode;
        {
            let tab = self.tab_mut();
            let selection = tab.selection();
            let Tab {
                doc, code, kind, ..
            } = tab;
            let TabKind::Markdown { parse, live } = kind else {
                unreachable!("plain-text tab returned early");
            };
            let parse = parse.output();
            match pane {
                Pane::Code => {
                    if mode == Mode::Live {
                        let pos = live.scroll_pos(doc, parse);
                        code.set_scroll_pos(pos);
                        mode = Mode::Code;
                        // The code pane was hidden, so reveal the caret there.
                        code.set_selection(selection);
                    } else if code.selection() != selection {
                        code.set_selection(selection);
                    }
                    // Same caret again would restart reveal and nudge a settled scroll.
                    code.request_focus(ctx);
                }
                Pane::Live => {
                    if mode == Mode::Code {
                        let pos = code.scroll_pos();
                        live.set_scroll_pos(doc, parse, pos);
                        mode = Mode::Live;
                        live.set_selection(selection);
                    } else if live.selection() != selection {
                        live.set_selection(selection);
                    }
                    live.request_focus(ctx);
                }
            }
            tab.focus = pane;
        }
        self.mode = mode;
        if self.mode != mode_before {
            self.remember_layout();
        }
    }

    /// Split → code → live → split.
    fn cycle_mode(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() || self.tab().is_plain_text() {
            return;
        }
        match self.mode {
            Mode::Split => {
                // Pretend live was showing so focus_pane carries its position.
                self.mode = Mode::Live;
                self.focus_pane(ctx, Pane::Code);
            }
            Mode::Code => self.focus_pane(ctx, Pane::Live),
            Mode::Live => {
                // The code pane was hidden: bring it to where live is.
                let pos = {
                    let tab = self.tab();
                    let (parse, live) = tab.markdown().expect("markdown tab");
                    live.scroll_pos(&tab.doc, parse.output())
                };
                self.tab_mut().code.set_scroll_pos(pos);
                self.mode = Mode::Split;
                self.focus_pane(ctx, Pane::Live);
            }
        }
        self.remember_layout();
    }

    /// Writes the mode, both minimaps, and the widths. A resize that only
    /// draws a pane narrower does not call this.
    fn remember_layout(&mut self) {
        if let Some(tab) = self.tabs.get(self.active) {
            self.layout.code_minimap = tab.code.show_minimap;
            if let Some(live) = tab.live() {
                self.layout.live_minimap = live.show_minimap;
            }
        }
        self.layout.mode = self.mode;
        self.zoom_save_due = None;
        self.layout.save();
    }

    /// Ctrl is down when the modifier state says so, or when this frame's
    /// key press carries Ctrl. A headless shortcut is only the key event,
    /// so the event has to count. Releasing Ctrl is a frame with neither.
    fn ctrl_held(ctx: &egui::Context) -> bool {
        ctx.input(|input| {
            if input.modifiers.command || input.modifiers.ctrl {
                return true;
            }
            input.events.iter().any(|event| match event {
                egui::Event::Key {
                    pressed: true,
                    modifiers,
                    ..
                } => modifiers.command || modifiers.ctrl,
                _ => false,
            })
        })
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // Releasing Ctrl settles a tab walk before this frame's keys run.
        if !Self::ctrl_held(ctx) {
            self.end_mru_walk();
        }
        // The close prompt names one tab. A chord here would switch tabs
        // under that question, and the answer would land on the wrong file.
        if self.confirm.is_some() {
            return;
        }
        // An overlay takes the keyboard. Only its own chord is consumed
        // here, so a key typed into the filter does not also save or switch
        // tabs. Other app chords, including one rebound onto Escape, stay
        // in the event list: Escape still closes the overlay.
        if self.show_keys {
            let toggle = ctx.input_mut(|i| self.keys.consume_action(i, Action::ShowKeys));
            if toggle {
                self.toggle_keys();
            }
            return;
        }
        if self.show_syntax {
            let toggle = ctx.input_mut(|i| self.keys.consume_action(i, Action::ShowSyntax));
            if toggle {
                self.toggle_syntax();
            }
            return;
        }
        if self.palette.is_open() {
            let (cmd, quick) = ctx.input_mut(|i| {
                (
                    self.keys.consume_action(i, Action::CommandPalette),
                    self.keys.consume_action(i, Action::QuickSwitcher),
                )
            });
            if cmd {
                self.toggle_palette(PaletteMode::Commands);
            } else if quick {
                self.toggle_palette(PaletteMode::Files);
            }
            return;
        }
        // App chords are taken before a pane sees the key. Matching is exact
        // (except an unshifted `Key::Plus` chord, which also accepts Shift on
        // US layouts when no exact `Shift+Plus` chord matches), so a pane
        // chord that adds Shift or Alt (Ctrl+Alt+1 is a heading,
        // Alt+Shift+Left moves a table column) is left for the pane.
        let actions = ctx.input_mut(|i| self.keys.consume(i, Scope::App));
        for action in actions {
            self.run_app_action(ctx, action);
        }
    }

    fn apply_zoom(&mut self, ctx: &egui::Context, changed: bool, save_now: bool) {
        if !changed {
            return;
        }
        ctx.set_zoom_factor(self.layout.zoom);
        if save_now {
            self.remember_layout();
        } else {
            self.zoom_save_due = Some(Instant::now() + ZOOM_SAVE_DEBOUNCE);
            ctx.request_repaint_after(ZOOM_SAVE_DEBOUNCE);
        }
        self.show_hint(format!("Zoom {}%", self.layout.zoom_percent()));
    }

    fn flush_zoom_save(&mut self, ctx: &egui::Context) {
        self.flush_zoom_save_at(ctx, Instant::now());
    }

    fn flush_zoom_save_at(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(due) = self.zoom_save_due else {
            return;
        };
        if now >= due {
            self.remember_layout();
        } else {
            ctx.request_repaint_after(due.saturating_duration_since(now));
        }
    }

    fn handle_zoom_gestures(&mut self, ctx: &egui::Context) {
        let mut line_steps = 0.0_f32;
        let mut point_delta = 0.0_f32;
        let mut pinch_factor = 1.0_f32;
        let mut consumed_wheel = false;
        let mut ended_wheel = false;
        ctx.input_mut(|i| {
            i.events.retain(|event| match event {
                egui::Event::MouseWheel {
                    unit,
                    delta,
                    phase,
                    modifiers,
                    ..
                } if modifiers.command || modifiers.ctrl => {
                    consumed_wheel = true;
                    match phase {
                        egui::TouchPhase::Move => match unit {
                            egui::MouseWheelUnit::Line => {
                                line_steps += delta.y;
                            }
                            egui::MouseWheelUnit::Point => {
                                point_delta += delta.y;
                            }
                            egui::MouseWheelUnit::Page => {}
                        },
                        egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                            ended_wheel = true;
                        }
                        egui::TouchPhase::Start => {}
                    }
                    false
                }
                egui::Event::Zoom(factor) => {
                    if factor.is_finite() && *factor > 0.0 {
                        pinch_factor *= *factor;
                    }
                    false
                }
                _ => true,
            });
            if consumed_wheel {
                i.smooth_scroll_delta = egui::Vec2::ZERO;
            }
            if (pinch_factor - 1.0).abs() < 1e-6
                && let Some(factor) = i.multi_touch().map(|t| t.zoom_delta)
                && factor.is_finite()
                && factor > 0.0
            {
                pinch_factor *= factor;
            }
        });
        let mut changed = false;
        if line_steps != 0.0 {
            changed |= self.layout.zoom_by_steps(line_steps);
        }
        if point_delta != 0.0 {
            changed |= self
                .layout
                .zoom_by_factor((point_delta * layout::SCROLL_ZOOM_SPEED).exp());
        }
        if (pinch_factor - 1.0).abs() > 1e-6 {
            changed |= self.layout.zoom_by_factor(pinch_factor);
        }
        if changed {
            self.apply_zoom(ctx, true, ended_wheel);
        } else if ended_wheel && self.zoom_save_due.is_some() {
            self.remember_layout();
        }
        self.flush_zoom_save(ctx);
    }

    fn run_app_action(&mut self, ctx: &egui::Context, action: Action) {
        // With no document, only opening, the sidebar, and the key list run.
        // A new action is blocked until it is named here, so it cannot call
        // `tab()` on an empty window.
        if self.tabs.is_empty()
            && !matches!(
                action,
                Action::OpenFile
                    | Action::OpenFolder
                    | Action::OpenConfig
                    | Action::NewFile
                    | Action::NewFolder
                    | Action::RecentFiles
                    | Action::ToggleSidebar
                    | Action::ToggleOutline
                    | Action::SearchFolder
                    | Action::ShowKeys
                    | Action::ShowSyntax
                    | Action::CommandPalette
                    | Action::QuickSwitcher
                    | Action::ReopenTab
                    | Action::ZoomIn
                    | Action::ZoomOut
                    | Action::ZoomReset
            )
        {
            return;
        }
        match action {
            Action::ToggleSidebar => self.toggle_sidebar(ctx),
            Action::ToggleOutline => {
                self.layout.outline_visible = !self.layout.outline_visible;
                self.remember_layout();
            }
            Action::RecentFiles => {
                self.show_keys = false;
                self.show_syntax = false;
                self.palette.close();
                if self.tabs.is_empty() {
                    // The pane already shows the list. Ctrl+R only clears a
                    // dialog that was covering it.
                    self.new_file = None;
                    self.new_folder = None;
                    self.recent_list = None;
                } else {
                    self.recent_list = match self.recent_list {
                        Some(_) => None,
                        None => {
                            self.new_file = None;
                            self.new_folder = None;
                            Some(0)
                        }
                    };
                }
            }
            Action::ToggleMinimap => {
                // The code pane and the live pane each keep their own
                // minimap. The choice is the window's, so every tab follows.
                let focus = if self.tab().is_plain_text() {
                    Pane::Code
                } else {
                    self.tab().focus
                };
                let on = match focus {
                    Pane::Code => !self.tab().code.show_minimap,
                    Pane::Live => !self.tab().live().is_some_and(|live| live.show_minimap),
                };
                for tab in &mut self.tabs {
                    match focus {
                        Pane::Code => tab.code.show_minimap = on,
                        Pane::Live => {
                            if let Some(live) = tab.live_mut() {
                                live.show_minimap = on;
                            }
                        }
                    }
                }
                self.remember_layout();
            }
            Action::CycleMode => {
                if !self.tab().is_plain_text() {
                    self.cycle_mode(ctx);
                }
            }
            Action::FocusCode => {
                if !self.tab().is_plain_text() {
                    self.focus_pane(ctx, Pane::Code);
                }
            }
            Action::FocusLive => {
                if !self.tab().is_plain_text() {
                    self.focus_pane(ctx, Pane::Live);
                }
            }
            Action::Back => self.go_back(),
            Action::Forward => self.go_forward(),
            Action::OpenFolder => {
                self.spawn_dialog(DialogKind::Folder);
            }
            Action::SaveAs => {
                if !self.tab().is_read_only() {
                    let id = self.tab().id;
                    self.spawn_dialog(DialogKind::SaveAs(id));
                }
            }
            Action::Save => {
                if !self.tab().is_read_only() {
                    self.save();
                }
            }
            Action::OpenFile => {
                self.spawn_dialog(DialogKind::Open);
            }
            Action::OpenConfig => self.open_config(),
            Action::ExportHtml => self.begin_export_html(),
            Action::ExportPdf => self.begin_export_pdf(),
            Action::Print => self.begin_print(),
            Action::CopyHtml => self.copy_as_html(ctx),
            Action::CloseTab => self.close_tab(self.active),
            Action::ReopenTab => self.reopen_closed(),
            Action::TabNext => self.cycle_mru(true),
            Action::TabPrevious => self.cycle_mru(false),
            Action::TabLeft => self.move_tab(-1),
            Action::TabRight => self.move_tab(1),
            Action::Tab1 => self.jump_tab(0),
            Action::Tab2 => self.jump_tab(1),
            Action::Tab3 => self.jump_tab(2),
            Action::Tab4 => self.jump_tab(3),
            Action::Tab5 => self.jump_tab(4),
            Action::Tab6 => self.jump_tab(5),
            Action::Tab7 => self.jump_tab(6),
            Action::Tab8 => self.jump_tab(7),
            Action::Tab9 => self.jump_tab(8),
            Action::NewFile => self.begin_new_file(),
            Action::NewFolder => self.begin_new_folder(),
            Action::ShowKeys => self.toggle_keys(),
            Action::ShowSyntax => self.toggle_syntax(),
            Action::CommandPalette => self.toggle_palette(PaletteMode::Commands),
            Action::QuickSwitcher => self.toggle_palette(PaletteMode::Files),
            Action::ZoomIn => {
                let changed = self.layout.zoom_in();
                self.apply_zoom(ctx, changed, true);
            }
            Action::ZoomOut => {
                let changed = self.layout.zoom_out();
                self.apply_zoom(ctx, changed, true);
            }
            Action::ZoomReset => {
                let changed = self.layout.zoom_reset();
                self.apply_zoom(ctx, changed, true);
            }
            Action::Find => self.open_find(ctx, false),
            Action::Replace => {
                if !self.tab().is_read_only() {
                    self.open_find(ctx, true);
                }
            }
            Action::FindNext => self.find_move(true),
            Action::FindPrevious => self.find_move(false),
            Action::GoToLine => self.open_goto(ctx),
            Action::SearchFolder => self.open_folder_search(ctx),
            // The search field reads this chord itself. It is not an app chord.
            Action::PinSearchResult => {}
            _ => {}
        }
    }

    /// Ctrl+F / Ctrl+H. A dialog already owns the keyboard, so find waits.
    fn open_find(&mut self, ctx: &egui::Context, replace: bool) {
        if self.tabs.is_empty() || self.modal_open() {
            return;
        }
        if replace && self.tab().is_read_only() {
            return;
        }
        self.goto.close();
        self.search.close();
        let selection = self.selection();
        let range = selection.range();
        let already_open = self.find_open;
        let seed = FindState::seed(self.tab().doc.slice(range.clone()).as_ref());
        {
            let tab = self.tab_mut();
            tab.find.open(range.start, seed, replace, already_open);
            // The bar takes the keys; the caret comes back when it closes.
            tab.code.release_focus(ctx);
            if let Some(live) = tab.live_mut() {
                live.release_focus(ctx);
            }
        }
        self.find_open = true;
    }

    /// Ctrl+G. A dialog already owns the keyboard, so the prompt waits.
    fn open_goto(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() || self.modal_open() {
            return;
        }
        self.find_open = false;
        self.search.close();
        self.goto.open();
        self.tab_mut().code.release_focus(ctx);
        if let Some(live) = self.tab_mut().live_mut() {
            live.release_focus(ctx);
        }
    }

    /// Ctrl+Shift+F. A hidden sidebar is shown, and the query takes the keys.
    fn open_folder_search(&mut self, ctx: &egui::Context) {
        if self.modal_open() {
            return;
        }
        self.find_open = false;
        self.goto.close();
        if !self.sidebar.visible {
            self.sidebar.visible = true;
            self.sidebar.save();
        }
        self.search.open();
        if !self.tabs.is_empty() {
            self.tab_mut().code.release_focus(ctx);
            if let Some(live) = self.tab_mut().live_mut() {
                live.release_focus(ctx);
            }
        }
    }

    fn find_move(&mut self, next: bool) {
        if self.tabs.is_empty() {
            return;
        }
        let selection = self.selection();
        let moved = {
            let tab = self.tab_mut();
            if next {
                tab.find.goto_next(&tab.doc, selection)
            } else {
                tab.find.goto_prev(&tab.doc, selection)
            }
        };
        if let Some(sel) = moved {
            self.show_match(sel);
        }
    }

    fn toggle_sidebar(&mut self, ctx: &egui::Context) {
        self.sidebar.visible = !self.sidebar.visible;
        self.sidebar.save();
        if self.sidebar.visible {
            self.browser.request_focus();
        } else if let Some(tab) = self.tabs.get(self.active) {
            let focus = tab.focus;
            self.focus_pane(ctx, focus);
        }
    }

    /// Ctrl+/ or F1 opens the list, and either key closes it. Another dialog
    /// keeps it shut.
    fn toggle_keys(&mut self) {
        if self.show_keys {
            self.close_keys();
            return;
        }
        if self.modal_open() {
            return;
        }
        self.recent_list = None;
        self.keys_query.clear();
        self.keys_focus_filter = true;
        self.show_keys = true;
    }

    fn close_keys(&mut self) {
        self.show_keys = false;
        self.keys_focus_filter = false;
        self.show_recent_if_empty();
        // The panes draw after this, under the modal layer from the previous
        // frame, and would surrender a focus request made now.
        // `finish_keys_focus` asks after they draw.
    }

    /// Ctrl+Shift+/ opens the cheatsheet, and the same chord closes it.
    /// Another dialog keeps it shut. Escape closes it from `syntax_ui`.
    fn toggle_syntax(&mut self) {
        if self.show_syntax {
            self.close_syntax();
            return;
        }
        if self.modal_open() {
            return;
        }
        self.recent_list = None;
        self.show_syntax = true;
    }

    fn close_syntax(&mut self) {
        self.show_syntax = false;
        self.show_recent_if_empty();
        // Same as `close_keys`: the panes would surrender a focus request
        // made before they draw. `finish_keys_focus` asks after they draw.
    }

    /// Ctrl+Shift+P opens the command palette (`>`), Ctrl+Shift+K opens the
    /// quick switcher (files and `#headings`). Pressing the same mode's chord
    /// closes it; pressing the other mode's chord switches modes in place.
    fn toggle_palette(&mut self, mode: PaletteMode) {
        if self.palette.is_open() {
            if self.palette.mode() == mode {
                self.close_palette();
            } else {
                self.palette.switch_mode(mode);
            }
            return;
        }
        if self.modal_open() {
            return;
        }
        self.recent_list = None;
        let root = self.browser.root().to_path_buf();
        let show_all = self.browser.show_all();
        self.palette.open(mode, &root, show_all);
    }

    fn close_palette(&mut self) {
        self.palette.close();
        self.show_recent_if_empty();
    }

    /// The key list, the syntax cheatsheet, or the command palette is up.
    fn overlay_open(&self) -> bool {
        self.show_keys || self.show_syntax || self.palette.is_open()
    }

    /// Puts keyboard focus back on the code or live pane that had it.
    ///
    /// `request_focus` clears the arrow lock. The lock sticks on the
    /// following frame, once the pane already had focus at the start of
    /// that frame (CRO-128). [`Self::finish_keys_focus`] arms that frame.
    fn restore_editor_focus(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() {
            return;
        }
        let tab = self.tab();
        match (&tab.kind, tab.focus) {
            (TabKind::Markdown { live, .. }, Pane::Live) => live.request_focus(ctx),
            _ => tab.code.request_focus(ctx),
        }
    }

    /// After the panes have drawn, on the frame an overlay closes: focus
    /// the pane it borrowed. The filter or the cheatsheet keeps focus while
    /// it is open. The arrow lock cannot stick on this same frame, because the
    /// pane did not have focus when the frame began, so the next frame arms
    /// it (CRO-128).
    fn finish_keys_focus(&mut self, ctx: &egui::Context) {
        if self.keys_arm_lock {
            self.keys_arm_lock = false;
            // begin_pass already saw the unlocked arrow. Drop that focus
            // move so the key edits the pane and the pane keeps the keyboard.
            ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
        }
        if std::mem::take(&mut self.keys_defer_focus) {
            return;
        }
        let closing = self.keys_return_focus && !self.overlay_open();
        self.keys_return_focus = self.overlay_open();
        // A new-file or rename prompt can replace the list on this frame.
        // That prompt owns the keyboard.
        if !closing || self.modal_open() {
            return;
        }
        self.restore_editor_focus(ctx);
        self.keys_arm_lock = true;
    }

    fn modal_open(&self) -> bool {
        self.recent_list.is_some()
            || self.confirm.is_some()
            || self.new_file.is_some()
            || self.new_folder.is_some()
            || self.overlay_open()
            || self.rename.is_some()
            || self.trash_confirm.is_some()
            || self.dialog.is_some()
    }

    /// Ctrl+Z and Ctrl+Y while the bar holds the keyboard. A field would
    /// undo its own text, and a button click leaves the panes unfocused.
    fn find_history_keys(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() || !self.find_open || self.modal_open() || self.tab().is_read_only()
        {
            return;
        }
        let (field, pane) = {
            let tab = self.tab();
            (
                tab.find.field_focused(ctx),
                tab.code.has_focus(ctx) || tab.live().is_some_and(|live| live.has_focus(ctx)),
            )
        };
        if pane && !field {
            return;
        }
        let actions = ctx.input_mut(|input| {
            let mut found = Vec::new();
            input.events.retain(|event| {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                else {
                    return true;
                };
                match self.keys.find(*key, *modifiers, Scope::Editor) {
                    Some(action @ (Action::Undo | Action::Redo)) => {
                        found.push(action);
                        false
                    }
                    _ => true,
                }
            });
            found
        });
        for action in actions {
            let restored = match action {
                Action::Undo => self.tab_mut().doc.undo(),
                Action::Redo => self.tab_mut().doc.redo(),
                _ => None,
            };
            if let Some(selection) = restored {
                self.show_match(selection);
                let tab = self.tab_mut();
                tab.find.sync_count(&tab.doc, selection);
            }
        }
    }

    /// Selects `selection` in the focused pane and mirrors it to the other.
    fn show_match(&mut self, selection: Selection) {
        self.show_match_in(self.active, selection);
    }

    fn show_match_in(&mut self, index: usize, selection: Selection) {
        let tab = &mut self.tabs[index];
        match (&mut tab.kind, tab.focus) {
            (TabKind::Markdown { live, .. }, Pane::Live) => {
                live.set_selection(selection);
                tab.code.mirror_selection(selection);
            }
            (TabKind::Markdown { live, .. }, Pane::Code) => {
                tab.code.set_selection(selection);
                live.mirror_selection(selection);
            }
            (TabKind::PlainText { .. }, _) => {
                tab.code.set_selection(selection);
            }
        }
    }

    /// Whether `index` has unsaved edits not already covered by an in-flight
    /// or queued save for its current document state.
    fn tab_has_unsaved_edits(&self, index: usize) -> bool {
        let tab = &self.tabs[index];
        if !tab.doc.is_dirty() {
            return false;
        }
        !self
            .saves
            .covers(tab.id, tab.doc_gen, tab.doc.current_save_token())
    }

    /// The first unsaved tab in strip order, if there is one.
    fn first_dirty_tab(&self) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.doc.is_dirty())
    }

    /// The first tab in strip order with edits not yet being saved.
    fn first_unsaved_tab(&self) -> Option<usize> {
        (0..self.tabs.len()).find(|&i| self.tab_has_unsaved_edits(i))
    }

    fn unsaved_count(&self) -> usize {
        (0..self.tabs.len())
            .filter(|&i| self.tab_has_unsaved_edits(i))
            .count()
    }

    fn dirty_labels(&self) -> Vec<String> {
        (0..self.tabs.len())
            .filter(|&i| self.tab_has_unsaved_edits(i))
            .map(|i| {
                self.tabs[i]
                    .doc
                    .path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "untitled".to_owned())
            })
            .collect()
    }

    /// One unsaved tab uses the single prompt. Several unsaved tabs use
    /// one list. Discard closes the window either way.
    fn guard_close(&mut self, ctx: &egui::Context) {
        let requested = ctx.input(|i| i.viewport().close_requested());
        if requested {
            // The one-second check may not have run since the last caret move.
            self.remember_session();
            if self.zoom_save_due.is_some() {
                self.remember_layout();
            }
        }
        let unsaved = self.unsaved_count();
        let pending_saves = self.saves.has_pending();
        if requested && !self.logged_close {
            let cancel = (unsaved > 0 || pending_saves) && !self.close_allowed;
            session::line(&format!("close_requested dirty={unsaved} cancel={cancel}"));
            self.logged_close = true;
        }
        if !requested {
            self.logged_close = false;
        }
        if requested && !self.close_allowed {
            if unsaved > 0 {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if unsaved == 1
                    && let Some(index) = self.first_unsaved_tab()
                {
                    if index != self.active {
                        self.activate(index);
                    }
                    let id = self.tabs[index].id;
                    self.confirm = Some(Confirm::Close(id));
                } else {
                    self.confirm = Some(Confirm::CloseAll);
                }
            } else if pending_saves {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.after_save.defer_window();
            }
        }
        if self.close_allowed {
            if self.zoom_save_due.is_some() {
                self.remember_layout();
            }
            if !self.logged_send {
                session::line("sending close");
                self.logged_send = true;
            }
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// Heartbeat, focus changes, and the e2e harness's timed quit.
    fn note_session(&mut self, ctx: &egui::Context) {
        let (path, dirty) = match self.tabs.get(self.active) {
            Some(tab) => (
                tab.doc
                    .path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "untitled".to_owned()),
                tab.doc.is_dirty(),
            ),
            None => ("none".to_owned(), false),
        };
        if self.focused.is_none() {
            session::line(&format!("first_frame path={path}"));
        }
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(false);
        if self.focused != Some(focused) {
            session::line(&format!("focus {focused}"));
            self.focused = Some(focused);
        }
        if self.last_beat.elapsed() >= session::heartbeat_every() {
            self.last_beat = Instant::now();
            session::line(&format!(
                "alive focused={focused} dirty={dirty} path={path}"
            ));
        }
        if let Some(after) = self.quit_after {
            let left = after.saturating_sub(self.started.elapsed());
            if left.is_zero() && !self.close_allowed {
                session::line("e2e_quit");
                self.close_allowed = true;
            } else if !left.is_zero() {
                // Wake once to close. Idle runs leave the repaint schedule alone.
                ctx.request_repaint_after(left);
            }
        }
    }

    fn file_name(&self) -> String {
        self.tab().title()
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let title = if self.tabs.is_empty() {
            "inkmark".to_owned()
        } else {
            let dirty = if self.tab().doc.is_dirty() {
                "● "
            } else {
                ""
            };
            format!("{dirty}{} — inkmark", self.file_name())
        };
        if title != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn banner_ui(&mut self, ui: &mut egui::Ui) {
        let mut dismiss_error = false;
        if let Some(message) = &self.error {
            ui.horizontal(|ui| {
                ui.label(RichText::new(message).color(theme::current(ui.ctx()).error));
                if ui.button("Dismiss").clicked() {
                    dismiss_error = true;
                }
            });
        }
        let mut fallback_export = None;
        let mut dismiss_fallback = false;
        if let Some(fallback) = &self.print_fallback {
            let can_export_pdf = self
                .index_of_tab(fallback.tab_id)
                .or_else(|| (!self.tabs.is_empty()).then_some(self.active))
                .is_some_and(|i| !self.tabs[i].is_plain_text());
            ui.horizontal_wrapped(|ui| {
                let label = ui.label(
                    "No Print portal backend is running (install xdg-desktop-portal-gtk or another Print portal). Export a PDF and open it in the default viewer instead?",
                );
                if !fallback.detail.is_empty() {
                    label.on_hover_text(&fallback.detail);
                }
                if can_export_pdf && ui.button("Export PDF…").clicked() {
                    fallback_export = Some(fallback.tab_id);
                }
                if ui.button("Dismiss").clicked() {
                    dismiss_fallback = true;
                }
            });
        }
        if dismiss_error {
            self.error = None;
        }
        if let Some(tab_id) = fallback_export {
            if self.begin_export_pdf_for(tab_id, true) {
                self.print_fallback = None;
            }
        } else if dismiss_fallback {
            self.print_fallback = None;
        }
        if self.tabs.is_empty() {
            return;
        }
        let Some(banner) = self.tab().banner else {
            return;
        };
        let mut action = None;
        let recovery_state = self.tab().recovery.clone();
        ui.horizontal(|ui| match banner {
            Banner::DiskChanged => {
                ui.label("This file was changed by another program.");
                if ui.button("Reload").clicked() {
                    action = Some("reload");
                }
                let keep_label = if self.tab().is_read_only() {
                    "Keep this view"
                } else {
                    "Keep mine"
                };
                if ui.button(keep_label).clicked() {
                    action = Some("keep");
                }
            }
            Banner::DiskMissing => {
                let message = if self.tab().is_read_only() {
                    "This file was deleted or moved."
                } else {
                    "This file was deleted or moved. Saving will recreate it."
                };
                ui.label(message);
                if ui.button("Dismiss").clicked() {
                    action = Some("keep");
                }
            }
            Banner::Recovery => match recovery_state {
                Some(PendingRecovery::File {
                    missing_on_disk: false,
                    ..
                }) => {
                    ui.label("Unsaved edits were recovered from a previous session.");
                    if ui.button("Restore").clicked() {
                        action = Some("recovery_restore");
                    }
                    if ui.button("Keep disk").clicked() {
                        action = Some("recovery_keep_disk");
                    }
                }
                Some(PendingRecovery::File {
                    missing_on_disk: true,
                    ..
                }) => {
                    ui.label(
                        "Unsaved edits were recovered from a previous session (file not on disk).",
                    );
                    if ui.button("Restore").clicked() {
                        action = Some("recovery_restore");
                    }
                    if ui.button("Discard").clicked() {
                        action = Some("recovery_discard");
                    }
                }
                Some(PendingRecovery::Untitled { .. }) => {
                    ui.label("Recovered unsaved draft from a previous session.");
                    if ui.button("Keep").clicked() {
                        action = Some("recovery_keep_untitled");
                    }
                    if ui.button("Discard").clicked() {
                        action = Some("recovery_discard");
                    }
                }
                None => {}
            },
        });
        match action {
            Some("reload") => self.reload(),
            Some("keep") => {
                let was_missing = banner == Banner::DiskMissing
                    || matches!(self.tab().disk, Some(Banner::DiskMissing));
                self.tab_mut().banner = None;
                self.tab_mut().disk = None;
                self.tab_mut().failed_reload_stamp = None;
                match self.tab_mut().doc.acknowledge_disk_state() {
                    Ok(()) => {
                        let tab = self.tab_mut();
                        tab.acknowledged_missing =
                            tab.doc.path().is_some() && !tab.doc.has_disk_stamp();
                    }
                    Err(e) => {
                        if was_missing {
                            self.tab_mut().acknowledged_missing = true;
                        }
                        self.error = Some(format!("Couldn't check the file: {e}"));
                    }
                }
            }
            Some("recovery_restore") => self.restore_active_recovery(),
            Some("recovery_keep_disk") => self.keep_disk_active_recovery(),
            Some("recovery_keep_untitled") => self.keep_untitled_active_recovery(),
            Some("recovery_discard") => self.discard_active_recovery(),
            _ => {}
        }
    }

    fn status_ui(&mut self, ui: &mut egui::Ui) {
        if self.tabs.is_empty() {
            self.status_empty(ui);
            return;
        }
        let head = self.selection().head;
        let (line, column, encoding, path, dirty, read_only, is_plain_text) = {
            let tab = self.tab();
            let doc = &tab.doc;
            let line = doc.byte_to_line(head);
            let column = doc.slice(doc.line_to_byte(line)..head).chars().count() + 1;
            let path = doc
                .path()
                .map_or_else(|| "untitled".into(), |p| p.display().to_string());
            (
                line,
                column,
                doc.encoding(),
                path,
                doc.is_dirty(),
                tab.is_read_only(),
                tab.is_plain_text(),
            )
        };
        let files_tip = binding_tip(&self.keys, Action::ToggleSidebar);
        let outline_tip = binding_tip(&self.keys, Action::ToggleOutline);
        let export_html_shortcut = self.keys.shortcut_text(Action::ExportHtml);
        let export_pdf_shortcut = self.keys.shortcut_text(Action::ExportPdf);
        let print_shortcut = self.keys.shortcut_text(Action::Print);
        let copy_html_shortcut = self.keys.shortcut_text(Action::CopyHtml);
        let mut toggle_files = false;
        let mut toggle_outline = false;
        let mut do_export_html = false;
        let mut do_export_pdf = false;
        let mut do_print = false;
        let mut do_copy_html = false;
        ui.horizontal(|ui| {
            // « and » are drawn by Hack. They sit at the outer edges.
            let files = ui
                .add(egui::Button::new("«").small())
                .on_hover_text(&files_tip);
            if files.clicked() {
                toggle_files = true;
            }
            ui.label(&path);
            if dirty {
                ui.label("●");
            }
            if let Some((hint, _)) = &self.hint {
                ui.label(RichText::new(hint).color(theme::current(ui.ctx()).hint));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let outline = ui
                    .add(egui::Button::new("»").small())
                    .on_hover_text(&outline_tip);
                if outline.clicked() {
                    toggle_outline = true;
                }
                ui.label(if encoding.bom { "UTF-8 BOM" } else { "UTF-8" });
                ui.label(match encoding.line_ending {
                    LineEnding::Lf => "LF",
                    LineEnding::CrLf => "CRLF",
                });
                ui.label(format!("Ln {}, Col {column}", line + 1));
                if !is_plain_text {
                    ui.menu_button("Export", |ui| {
                        let export_html_btn =
                            egui::Button::new("Export HTML…").shortcut_text(&export_html_shortcut);
                        if ui.add(export_html_btn).clicked() {
                            do_export_html = true;
                            ui.close();
                        }
                        let export_pdf_btn =
                            egui::Button::new("Export PDF…").shortcut_text(&export_pdf_shortcut);
                        if ui.add(export_pdf_btn).clicked() {
                            do_export_pdf = true;
                            ui.close();
                        }
                        let print_btn = egui::Button::new("Print…").shortcut_text(&print_shortcut);
                        if ui.add(print_btn).clicked() {
                            do_print = true;
                            ui.close();
                        }
                        let copy_btn =
                            egui::Button::new("Copy as HTML").shortcut_text(&copy_html_shortcut);
                        if ui.add(copy_btn).clicked() {
                            do_copy_html = true;
                            ui.close();
                        }
                    });
                }
                if read_only {
                    ui.label("read-only");
                }
            });
        });
        let ctx = ui.ctx().clone();
        if toggle_files {
            self.toggle_sidebar(&ctx);
        }
        if toggle_outline {
            self.layout.outline_visible = !self.layout.outline_visible;
            self.remember_layout();
        }
        if do_export_html {
            self.begin_export_html();
        }
        if do_export_pdf {
            self.begin_export_pdf();
        }
        if do_print {
            self.begin_print();
        }
        if do_copy_html {
            self.copy_as_html(&ctx);
        }
    }

    /// Status bar with no document: the sidebar and outline toggles stay.
    fn status_empty(&mut self, ui: &mut egui::Ui) {
        let files_tip = binding_tip(&self.keys, Action::ToggleSidebar);
        let outline_tip = binding_tip(&self.keys, Action::ToggleOutline);
        let mut toggle_files = false;
        let mut toggle_outline = false;
        ui.horizontal(|ui| {
            let files = ui
                .add(egui::Button::new("«").small())
                .on_hover_text(&files_tip);
            if files.clicked() {
                toggle_files = true;
            }
            ui.label("No file open");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let outline = ui
                    .add(egui::Button::new("»").small())
                    .on_hover_text(&outline_tip);
                if outline.clicked() {
                    toggle_outline = true;
                }
            });
        });
        let ctx = ui.ctx().clone();
        if toggle_files {
            self.toggle_sidebar(&ctx);
        }
        if toggle_outline {
            self.layout.outline_visible = !self.layout.outline_visible;
            self.remember_layout();
        }
    }

    /// While a dialog is open the panes don't get keys (typing mustn't edit
    /// the document behind it); focus returns when it closes.
    fn hold_focus_for_dialogs(&mut self, ctx: &egui::Context) {
        let open = self.recent_list.is_some()
            || self.confirm.is_some()
            || self.new_file.is_some()
            || self.new_folder.is_some()
            || self.overlay_open()
            || self.rename.is_some()
            || self.trash_confirm.is_some();
        if self.tabs.is_empty() {
            if open {
                ctx.memory_mut(|m| m.surrender_focus(egui::Id::unique("file_browser")));
            }
            self.modal_was_open = open;
            return;
        }
        // The filter or the cheatsheet holds the keyboard while that overlay
        // is open. Releasing the browser keeps the sidebar from taking keys.
        // The editor is focused again when the overlay closes (CRO-128).
        if self.overlay_open() {
            ctx.memory_mut(|m| m.surrender_focus(egui::Id::unique("file_browser")));
            self.modal_was_open = true;
            return;
        }
        if open {
            self.tab_mut().code.release_focus(ctx);
            if let Some(live) = self.tab_mut().live_mut() {
                live.release_focus(ctx);
            }
            ctx.memory_mut(|m| m.surrender_focus(egui::Id::unique("file_browser")));
        } else if self.modal_was_open {
            self.restore_editor_focus(ctx);
        }
        self.modal_was_open = open;
    }

    /// The recent-files dialog, while a document is open. An empty window
    /// draws the same rows in the pane instead, so this stays closed.
    fn recent_ui(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() {
            self.recent_list = None;
            return;
        }
        let Some(mut selected) = self.recent_list else {
            return;
        };
        let entries = self.recent.entries().to_vec();
        let (up, down, enter, escape) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if entries.is_empty() || escape {
            self.recent_list = None;
            return;
        }
        if up {
            selected = selected.saturating_sub(1);
        }
        if down {
            selected = (selected + 1).min(entries.len() - 1);
        }
        let mut chosen = enter.then(|| entries[selected].clone());
        egui::Modal::new(egui::Id::unique("recent")).show(ctx, |ui| {
            ui.set_min_width(480.0);
            ui.heading("Recent files");
            ui.add_space(6.0);
            if let Some(path) = Self::recent_rows(ui, &entries, selected, false) {
                chosen = Some(path);
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("Up/Down select · Enter open · Esc close")
                    .small()
                    .weak(),
            );
        });
        self.recent_list = Some(selected);
        if let Some(path) = chosen {
            self.recent_list = None;
            self.request_open(path);
        }
    }

    /// Recent-file rows. The clicked path, when a row was clicked.
    /// `reveal` scrolls the selected row into view. The modal list passes
    /// false; it has no scroll parent.
    fn recent_rows(
        ui: &mut egui::Ui,
        entries: &[PathBuf],
        selected: usize,
        reveal: bool,
    ) -> Option<PathBuf> {
        let mut chosen = None;
        for (i, path) in entries.iter().enumerate() {
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let dir = path
                .parent()
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            let missing = if path.exists() { "" } else { "  (missing)" };
            let text = RichText::new(format!("{name}{missing}")).strong();
            let row = ui.selectable_label(i == selected, text).on_hover_text(&dir);
            if reveal && i == selected {
                row.scroll_to_me(Some(egui::Align::Center));
            }
            ui.label(RichText::new(dir).small().weak());
            if row.clicked() {
                chosen = Some(path.clone());
            }
        }
        chosen
    }

    /// Recent files in the empty pane, where a document would be. Not a
    /// dialog: the sidebar beside it still receives clicks. With nothing
    /// recent, Open and New are the way back to a document.
    fn empty_pane(&mut self, ui: &mut egui::Ui) {
        let entries = self.recent.entries().to_vec();
        if entries.is_empty() {
            self.empty_recent = 0;
        } else if self.empty_recent >= entries.len() {
            self.empty_recent = entries.len() - 1;
        }
        let ctx = ui.ctx().clone();
        let keys = !self.modal_open() && !self.search.is_open() && !self.browser.has_focus(&ctx);
        let mut open_path = None;
        let mut reveal = false;
        if keys && !entries.is_empty() {
            let (up, down, enter) = ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::ArrowUp),
                    i.consume_key(Modifiers::NONE, Key::ArrowDown),
                    i.consume_key(Modifiers::NONE, Key::Enter),
                )
            });
            if up {
                self.empty_recent = self.empty_recent.saturating_sub(1);
                reveal = true;
            }
            if down {
                self.empty_recent = (self.empty_recent + 1).min(entries.len() - 1);
                reveal = true;
            }
            if enter {
                open_path = Some(entries[self.empty_recent].clone());
            }
        }
        let selected = self.empty_recent;
        let mut chosen = None;
        let mut open_file = false;
        let mut new_file = false;
        ui.add_space(24.0);
        ui.horizontal(|ui| {
            ui.add_space(24.0);
            ui.vertical(|ui| {
                ui.heading("Recent files");
                ui.add_space(6.0);
                if entries.is_empty() {
                    ui.label("No recent files");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Open…").clicked() {
                            open_file = true;
                        }
                        if ui.button("New").clicked() {
                            new_file = true;
                        }
                    });
                } else {
                    // Ten entries are two rows each. A short window clips the
                    // lower ones unless this list scrolls and follows the
                    // selection. The hint stays put, under the list.
                    let hint = 28.0;
                    let height = (ui.max_rect().bottom() - ui.cursor().min.y - hint).max(40.0);
                    egui::ScrollArea::vertical()
                        .id_salt("empty_recent")
                        .auto_shrink([false, false])
                        .animated(false)
                        .max_height(height)
                        .show(ui, |ui| {
                            chosen = Self::recent_rows(ui, &entries, selected, reveal);
                        });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Up/Down select · Enter open").small().weak());
                }
            });
        });
        if let Some(path) = open_path.or(chosen) {
            self.request_open(path);
        } else if open_file {
            self.spawn_dialog(DialogKind::Open);
        } else if new_file {
            self.begin_new_file();
        }
    }

    fn confirm_ui(&mut self, ctx: &egui::Context) {
        let Some(confirm) = self.confirm.clone() else {
            return;
        };
        let all = matches!(confirm, Confirm::CloseAll);
        let labels = if all { self.dirty_labels() } else { Vec::new() };
        let name = match &confirm {
            Confirm::CloseAll => String::new(),
            Confirm::Close(id) | Confirm::CloseTab(id) => {
                let id = *id;
                self.tabs
                    .iter()
                    .find(|tab| tab.id == id)
                    .map(|tab| tab.title())
                    .unwrap_or_else(|| "untitled".to_owned())
            }
        };
        let mut choice = None;
        egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            if all {
                ui.label("These files have unsaved changes:");
                for label in &labels {
                    ui.label(label);
                }
            } else {
                ui.label(format!("{name} has unsaved changes."));
            }
            ui.horizontal(|ui| {
                let save = if all { "Save all" } else { "Save" };
                let discard = if all { "Discard all" } else { "Discard" };
                if ui.button(save).clicked() {
                    choice = Some("save");
                }
                if ui.button(discard).clicked() {
                    choice = Some("discard");
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    choice = Some("cancel");
                }
            });
        });
        let Some(choice) = choice else { return };
        self.confirm = None;
        match (choice, confirm) {
            ("save", Confirm::Close(id)) => {
                let Some(index) = self.index_of_tab(id) else {
                    return;
                };
                if index != self.active {
                    self.activate(index);
                }
                self.after_save.defer_window();
                self.save();
            }
            ("save", Confirm::CloseTab(id)) => {
                let Some(index) = self.index_of_tab(id) else {
                    return;
                };
                if index != self.active {
                    self.activate(index);
                }
                self.after_save.defer_tab(id);
                self.save();
            }
            ("save", Confirm::CloseAll) => {
                self.after_save.defer_window();
                if let Some(index) = self.first_unsaved_tab() {
                    if index != self.active {
                        self.activate(index);
                    }
                    self.save();
                } else if !self.saves.has_pending() {
                    self.after_save.window = false;
                    self.close_allowed = true;
                }
            }
            ("discard", Confirm::Close(id)) => {
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
                    && tab.doc.is_dirty()
                {
                    tab.clear_recovery(true);
                }
                self.close_allowed = true;
            }
            ("discard", Confirm::CloseAll) => {
                for tab in &mut self.tabs {
                    if tab.doc.is_dirty() {
                        tab.clear_recovery(true);
                    }
                }
                self.close_allowed = true;
            }
            ("discard", Confirm::CloseTab(id)) => {
                if let Some(index) = self.index_of_tab(id) {
                    self.tabs[index].clear_recovery(true);
                    self.remove_tab(index);
                }
            }
            ("cancel", Confirm::Close(_) | Confirm::CloseAll) => {
                self.after_save.window = false;
            }
            ("cancel", Confirm::CloseTab(id)) => {
                self.after_save.cancel_tab(id);
            }
            _ => {}
        }
    }

    fn begin_new_file(&mut self) {
        if self.new_file.is_some()
            || self.new_folder.is_some()
            || self.confirm.is_some()
            || self.rename.is_some()
            || self.trash_confirm.is_some()
        {
            return;
        }
        self.recent_list = None;
        self.show_keys = false;
        self.show_syntax = false;
        self.new_file = Some(NewFilePrompt {
            dir: self.browser.new_file_dir(),
            name: String::new(),
            error: None,
        });
    }

    fn begin_new_folder(&mut self) {
        if self.new_folder.is_some()
            || self.new_file.is_some()
            || self.confirm.is_some()
            || self.rename.is_some()
            || self.trash_confirm.is_some()
        {
            return;
        }
        self.recent_list = None;
        self.show_keys = false;
        self.show_syntax = false;
        self.new_folder = Some(NewFilePrompt {
            dir: self.browser.new_file_dir(),
            name: String::new(),
            error: None,
        });
    }

    /// Creates the named folder and selects it. The open document stays put.
    fn submit_new_folder(&mut self) {
        let Some(prompt) = self.new_folder.clone() else {
            return;
        };
        match create_new_folder(&prompt.dir, &prompt.name) {
            Ok(path) => {
                self.new_folder = None;
                self.browser.note_dir_created(&path);
            }
            Err(NewFolderError::Exists(_)) => {
                if let Some(prompt) = &mut self.new_folder {
                    prompt.error = Some("A folder with that name already exists.".into());
                }
            }
            Err(NewFolderError::Empty) => {
                if let Some(prompt) = &mut self.new_folder {
                    prompt.error = Some("Enter a folder name.".into());
                }
            }
            Err(NewFolderError::Invalid) => {
                if let Some(prompt) = &mut self.new_folder {
                    prompt.error =
                        Some("A folder name can't contain / or \\, or be . or ..".into());
                }
            }
            Err(NewFolderError::Io(message)) => {
                self.new_folder = None;
                self.error = Some(format!("Couldn't create the folder: {message}"));
            }
        }
    }

    fn new_folder_ui(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.new_folder.clone() else {
            return;
        };
        let detail = prompt.dir.display().to_string();
        let (submit, cancel) = name_modal(
            ctx,
            PromptText {
                id: "new_folder",
                heading: "New folder",
                detail: &detail,
                action: "Create",
            },
            &mut prompt.name,
            prompt.error.as_deref(),
            None,
        );
        if cancel {
            self.new_folder = None;
            self.show_recent_if_empty();
            return;
        }
        self.new_folder = Some(prompt);
        if submit {
            self.submit_new_folder();
        }
    }

    /// The chords in effect, grouped and filtered. Escape, Ctrl+/, or F1
    /// closes the list. The filter is focused when the list opens, and it
    /// keeps that focus until the list closes.
    fn keys_ui(&mut self, ctx: &egui::Context) {
        if !self.show_keys {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close_keys();
            return;
        }
        let field = egui::Id::unique("keys_filter");
        let os = ctx.os();
        // Stay inside a small window. 640×420 is the preferred size; the
        // e2e viewport is 480×320, and a fixed minimum overflows it.
        let screen = ctx.content_rect();
        let pad = 32.0;
        let max_w = (screen.width() - pad * 2.0).max(200.0);
        let max_h = (screen.height() - pad * 2.0).max(160.0);
        // Preferred size, but never wider or taller than this window. The
        // e2e viewport is 480×320.
        let width = max_w.min(640.0);
        let list_h = (max_h - 140.0).clamp(80.0, 420.0);
        egui::Modal::new(egui::Id::unique("keys")).show(ctx, |ui| {
            ui.set_width(width);
            ui.heading("Key bindings");
            ui.add_space(4.0);
            // The modal's first frame only measures, and a focus request
            // there is dropped. Ask once, on the frame that can hold it.
            // Asking again later interrupts IME composition.
            if self.keys_focus_filter && !ui.is_sizing_pass() {
                self.keys_focus_filter = false;
                ui.memory_mut(|m| m.request_focus(field));
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.keys_query)
                    .id(field)
                    .hint_text("Filter by name or key")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(6.0);
            let rows = self.overlay_rows(os);
            // A stable height, capped by the window. The modal keeps whatever
            // size it had last frame, so a list that shrank to one filter
            // result would clip the next, taller result.
            let scroll_width = ui.available_width();
            ui.allocate_ui(egui::vec2(scroll_width, list_h), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if rows.is_empty() {
                        ui.label("No matching shortcuts");
                        return;
                    }
                    let mut shown: Option<keys::Group> = None;
                    for (group, chord, description) in &rows {
                        if shown != Some(*group) {
                            if shown.is_some() {
                                ui.add_space(8.0);
                            }
                            ui.label(RichText::new(group.label()).strong());
                            shown = Some(*group);
                        }
                        // Wrap, so a long row cannot stretch the dialog
                        // past the window.
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(chord).strong());
                            ui.add_space(16.0);
                            ui.label(description);
                        });
                    }
                });
            });
            ui.add_space(6.0);
            let close = self.keys.platform_text(os, Action::ShowKeys);
            ui.label(
                RichText::new(format!("Esc or {close} closes"))
                    .small()
                    .weak(),
            );
        });
        // The filter read these. The pane must not apply them too.
        self.eat_overlay_keys(ctx);
    }

    /// One row of the overlay: group, chord text for this machine, description.
    ///
    /// Actions come from [`keys::KeyMap::bindings`], the same rows input
    /// handling reads. Pointer gestures follow the actions in their group.
    fn overlay_rows(&self, os: egui::os::OperatingSystem) -> Vec<(keys::Group, String, String)> {
        let query = self.keys_query.trim().to_lowercase();
        let mut rows = Vec::new();
        for group in keys::Group::ALL {
            for action in Action::ALL {
                let binding_group = self.keys.bindings()[action.index()].group;
                let description = self.keys.bindings()[action.index()].description;
                if binding_group != group || !self.keys.matches_lower(action, os, &query) {
                    continue;
                }
                let chord = self.keys.platform_text(os, action);
                let chord = if chord.is_empty() {
                    "unbound".to_owned()
                } else {
                    chord
                };
                rows.push((group, chord, description.to_owned()));
            }
            for gesture in keys::GESTURES {
                if gesture.group == group && gesture.matches_lower(&query) {
                    rows.push((
                        group,
                        gesture.platform_keys(os),
                        gesture.description.to_owned(),
                    ));
                }
            }
        }
        rows
    }

    /// Drops key and text events the filter already applied, so the pane
    /// behind the overlay does not type or move.
    fn eat_overlay_keys(&self, ctx: &egui::Context) {
        ctx.input_mut(|input| {
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key { .. }
                        | egui::Event::Text(_)
                        | egui::Event::Paste(_)
                        | egui::Event::Copy
                        | egui::Event::Cut
                        | egui::Event::Ime(_)
                )
            });
        });
    }

    /// The Markdown cheatsheet. Each row is the source in the code font and
    /// the same source through the live renderer. Escape or Ctrl+Shift+/
    /// closes it. Clicking a row inserts that snippet at the caret.
    fn syntax_ui(&mut self, ctx: &egui::Context) {
        if !self.show_syntax {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close_syntax();
            return;
        }
        self.sync_syntax_type();
        if let Some(cache) = self.images.clone() {
            self.syntax.share_images(cache, u64::MAX);
        }
        self.syntax.begin_rows();
        let screen = ctx.content_rect();
        let pad = 32.0;
        let max_w = (screen.width() - pad * 2.0).max(200.0);
        let max_h = (screen.height() - pad * 2.0).max(160.0);
        // Preferred size, but never wider or taller than this window. The
        // e2e viewport is 480×320.
        let width = max_w.min(760.0);
        let list_h = (max_h - 160.0).clamp(80.0, 480.0);
        let close = self.keys.platform_text(ctx.os(), Action::ShowSyntax);
        let sheet = egui::Id::unique("syntax_sheet");
        let mut clicked = None;
        egui::Modal::new(egui::Id::unique("syntax")).show(ctx, |ui| {
            ui.set_width(width);
            // A focus target on this layer, so the pane underneath gives up
            // the keyboard. Registered before the rows, so a row click stays
            // on top. Asking again each frame would reset that focus.
            let _focus = ui.interact(
                egui::Rect::from_min_size(ui.cursor().min, egui::vec2(1.0, 1.0)),
                sheet,
                egui::Sense::click(),
            );
            if !ui.is_sizing_pass() && !ui.memory(|m| m.has_focus(sheet)) {
                ui.memory_mut(|m| m.request_focus(sheet));
            }
            ui.heading("Markdown syntax");
            ui.add_space(4.0);
            ui.columns_const(|[left, right]| {
                left.label(RichText::new("Syntax").strong());
                right.label(RichText::new("Rendered").strong());
            });
            ui.add_space(4.0);
            let scroll_width = ui.available_width();
            ui.allocate_ui(egui::vec2(scroll_width, list_h), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (index, row) in inkmark_view::parsed_samples().iter().enumerate() {
                        if self
                            .syntax
                            .show_row(ui, index, row.source, &row.doc, &row.parse)
                        {
                            clicked = Some(index);
                        }
                    }
                });
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Esc or {close} closes. Click a row to insert it."))
                    .small()
                    .weak(),
            );
        });
        if let Some(index) = clicked {
            let source = inkmark_view::parsed_samples()[index].source.to_owned();
            self.insert_snippet(ctx, &source);
        }
        self.eat_overlay_keys(ctx);
    }

    /// Font sizes from the open tab, so the two columns match the panes.
    fn sync_syntax_type(&mut self) {
        let (text_size, text_height, _) = self.current_live_style();
        if let Some(tab) = self.tabs.get(self.active) {
            self.syntax.set_type_size(
                tab.code.font_size,
                tab.code.line_height,
                text_size,
                text_height,
            );
            return;
        }
        let code_size = self.settings.code_size.unwrap_or(CODE_SIZE);
        self.syntax.set_type_size(
            code_size,
            (code_size * CODE_LINE).round(),
            text_size,
            text_height,
        );
    }

    fn insert_snippet(&mut self, ctx: &egui::Context, source: &str) {
        if self.tabs.is_empty() || self.tab().is_plain_text() {
            ctx.copy_text(source.to_owned());
            self.show_hint("Copied the snippet");
            return;
        }
        let before = self.selection();
        let range = before.range();
        let after = Selection::caret(range.start + source.len());
        if self
            .tab_mut()
            .doc
            .apply(
                vec![inkmark_buffer::Edit::replace(range, source)],
                before,
                after,
                inkmark_buffer::EditKind::Other,
            )
            .is_ok()
        {
            self.show_match(after);
        }
    }

    fn palette_ui(&mut self, ctx: &egui::Context) {
        if !self.palette.is_open() {
            return;
        }
        let root = self.browser.root().to_path_buf();
        let show_all = self.browser.show_all();
        let available_actions = self.palette_available_actions();
        let open_tabs = self.palette_open_tabs();
        let headings = self.palette_headings();
        let has_document = !self.tabs.is_empty();
        let is_markdown = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| !tab.is_plain_text());
        let caret = self
            .tabs
            .get(self.active)
            .map(|tab| tab.selection().head)
            .unwrap_or(0);
        let pctx = PaletteContext {
            root: &root,
            show_all,
            keys: &self.keys,
            available_actions: &available_actions,
            open_tabs: &open_tabs,
            headings: &headings,
            has_document,
            is_markdown,
            caret,
        };
        let step = self.palette.show(ctx, &pctx);
        match step.choice {
            PaletteChoice::None => {}
            PaletteChoice::Closed => {
                self.show_recent_if_empty();
                if step.via_click && !self.tabs.is_empty() && !self.modal_open() {
                    self.keys_defer_focus = true;
                }
            }
            PaletteChoice::RunAction(action) => {
                self.run_palette_action(ctx, action);
                if step.via_click
                    && !self.tabs.is_empty()
                    && !self.modal_open()
                    && self.keys_return_focus
                {
                    self.keys_defer_focus = true;
                }
            }
            PaletteChoice::OpenFile { path, pin } => {
                self.open_tab(path, pin);
                if step.via_click && !self.tabs.is_empty() && !self.modal_open() {
                    self.keys_defer_focus = true;
                }
            }
            PaletteChoice::ActivateTab { tab_id, pin } => {
                if let Some(index) = self.index_of_tab(tab_id) {
                    if pin {
                        self.tabs[index].preview = false;
                    }
                    self.activate(index);
                }
                if step.via_click && !self.tabs.is_empty() && !self.modal_open() {
                    self.keys_defer_focus = true;
                }
            }
            PaletteChoice::JumpHeading(offset) => {
                if !self.tabs.is_empty() {
                    let here = self.here();
                    self.jump_to(offset);
                    self.remember(here);
                    if step.via_click {
                        self.keys_defer_focus = true;
                    }
                }
            }
        }
        self.eat_overlay_keys(ctx);
    }

    fn palette_available_actions(&self) -> Vec<Action> {
        let has_browser_selection = self.browser.selected().is_some();
        if self.tabs.is_empty() {
            return Action::ALL
                .into_iter()
                .filter(|&action| {
                    matches!(
                        action,
                        Action::OpenFile
                            | Action::OpenFolder
                            | Action::OpenConfig
                            | Action::NewFile
                            | Action::NewFolder
                            | Action::RecentFiles
                            | Action::ToggleSidebar
                            | Action::ToggleOutline
                            | Action::SearchFolder
                            | Action::ShowKeys
                            | Action::ShowSyntax
                            | Action::QuickSwitcher
                            | Action::ReopenTab
                            | Action::ZoomIn
                            | Action::ZoomOut
                            | Action::ZoomReset
                    ) || (has_browser_selection
                        && matches!(action, Action::Rename | Action::MoveToTrash))
                })
                .collect();
        }
        let tab = self.tab();
        let plain_text = tab.is_plain_text();
        let read_only = tab.is_read_only();
        let has_file_target = tab.doc.path().is_some() || has_browser_selection;
        let tab_count = self.tabs.len();

        Action::ALL
            .into_iter()
            .filter(|&action| {
                if matches!(action, Action::CommandPalette | Action::PinSearchResult) {
                    return false;
                }
                if matches!(action, Action::Rename | Action::MoveToTrash) && !has_file_target {
                    return false;
                }
                if matches!(
                    action,
                    Action::TabNext | Action::TabPrevious | Action::TabLeft | Action::TabRight
                ) && tab_count < 2
                {
                    return false;
                }
                let tab_slot = match action {
                    Action::Tab1 => Some(1),
                    Action::Tab2 => Some(2),
                    Action::Tab3 => Some(3),
                    Action::Tab4 => Some(4),
                    Action::Tab5 => Some(5),
                    Action::Tab6 => Some(6),
                    Action::Tab7 => Some(7),
                    Action::Tab8 => Some(8),
                    Action::Tab9 => Some(9),
                    _ => None,
                };
                if tab_slot.is_some_and(|slot| slot > tab_count || tab_count < 2) {
                    return false;
                }
                if plain_text
                    && (action.scope() == Scope::Table
                        || action.heading_level().is_some()
                        || matches!(
                            action,
                            Action::CycleMode
                                | Action::FocusCode
                                | Action::FocusLive
                                | Action::ExportHtml
                                | Action::ExportPdf
                                | Action::CopyHtml
                                | Action::Print
                                | Action::Bold
                                | Action::Italic
                                | Action::Code
                                | Action::Strikethrough
                                | Action::Link
                                | Action::ToggleTask
                        ))
                {
                    return false;
                }
                if read_only
                    && matches!(
                        action,
                        Action::Save
                            | Action::SaveAs
                            | Action::Replace
                            | Action::Undo
                            | Action::Redo
                            | Action::DeleteWordLeft
                            | Action::DeleteWordRight
                    )
                {
                    return false;
                }
                true
            })
            .collect()
    }

    fn palette_open_tabs(&self) -> Vec<OpenTabInfo> {
        let mut seen = vec![false; self.tabs.len()];
        let mut out = Vec::with_capacity(self.tabs.len());
        for &index in &self.mru {
            if let Some(tab) = self.tabs.get(index)
                && !seen[index]
            {
                seen[index] = true;
                out.push(OpenTabInfo {
                    tab_id: tab.id,
                    path: tab.doc.path().map(Path::to_path_buf),
                    title: tab.title(),
                    dirty: tab.doc.is_dirty(),
                    active: index == self.active,
                });
            }
        }
        for (index, tab) in self.tabs.iter().enumerate() {
            if !seen[index] {
                out.push(OpenTabInfo {
                    tab_id: tab.id,
                    path: tab.doc.path().map(Path::to_path_buf),
                    title: tab.title(),
                    dirty: tab.doc.is_dirty(),
                    active: index == self.active,
                });
            }
        }
        out
    }

    fn palette_headings(&mut self) -> Vec<HeadingItem> {
        let Some(tab) = self.tabs.get(self.active) else {
            return Vec::new();
        };
        let Some(parse) = tab.parse() else {
            return Vec::new();
        };
        self.outline
            .refresh(tab.id, parse.revision(), &tab.doc, parse.output());
        self.outline
            .rows()
            .iter()
            .map(|heading| HeadingItem {
                level: heading.level,
                text: heading.text.clone(),
                offset: heading.offset,
                line: tab.doc.byte_to_line(heading.offset) + 1,
            })
            .collect()
    }

    fn run_palette_action(&mut self, ctx: &egui::Context, action: Action) {
        match action.scope() {
            Scope::App => {
                let sidebar_was_visible = self.sidebar.visible;
                self.run_app_action(ctx, action);
                let moved_focus_to_panel = matches!(
                    action,
                    Action::Find | Action::Replace | Action::GoToLine | Action::SearchFolder
                ) || (action == Action::ToggleSidebar
                    && !sidebar_was_visible
                    && self.sidebar.visible);
                if moved_focus_to_panel {
                    self.keys_return_focus = false;
                    self.modal_was_open = false;
                }
            }
            Scope::Browser => {
                let target = self
                    .tabs
                    .get(self.active)
                    .and_then(|tab| tab.doc.path().map(Path::to_path_buf))
                    .or_else(|| self.browser.selected().map(Path::to_path_buf));
                if let Some(path) = target {
                    match action {
                        Action::Rename => self.begin_rename(path),
                        Action::MoveToTrash => self.trash_confirm = Some(path),
                        _ => {}
                    }
                }
            }
            Scope::Editor | Scope::Table => {
                if self.tabs.is_empty() {
                    return;
                }
                let use_code = self.tab().is_plain_text()
                    || self.tab().focus == Pane::Code
                    || matches!(
                        action,
                        Action::SelectWord | Action::SelectParagraph | Action::MatchBracket
                    );
                let current_sel = self.selection();
                let (executed, new_selection) = {
                    let tab = self.tab_mut();
                    let Tab {
                        doc, code, kind, ..
                    } = tab;
                    if use_code {
                        code.mirror_selection(current_sel);
                        let parse_out = match kind {
                            TabKind::Markdown { parse, .. } => Some(parse.output()),
                            TabKind::PlainText { .. } => None,
                        };
                        let ok = code.execute_action(doc, parse_out, action);
                        (ok, code.selection())
                    } else if let TabKind::Markdown { parse, live } = kind {
                        let ok = live.execute_action(doc, parse.output(), action);
                        (ok, live.selection())
                    } else {
                        (false, code.selection())
                    }
                };
                if executed {
                    self.show_match(new_selection);
                } else if action.scope() == Scope::Table {
                    self.show_hint("Move the caret into a table first");
                }
            }
            Scope::Search => {}
        }
    }

    /// Creates the named file and opens it in a tab. The empty file stays
    /// on disk even if a later close of that tab is refused.
    fn submit_new_file(&mut self) {
        let Some(prompt) = self.new_file.clone() else {
            return;
        };
        match create_new_file(&prompt.dir, &prompt.name) {
            Ok(path) => {
                self.new_file = None;
                self.browser.note_created(&path);
                self.request_open(path);
            }
            Err(NewFileError::Exists(_)) => {
                if let Some(prompt) = &mut self.new_file {
                    prompt.error = Some("A file with that name already exists.".into());
                }
            }
            Err(NewFileError::Empty | NewFileError::Invalid) => {
                if let Some(prompt) = &mut self.new_file {
                    prompt.error = Some("Enter a file name.".into());
                }
            }
            Err(NewFileError::Io(message)) => {
                self.new_file = None;
                self.error = Some(format!("Couldn't create the file: {message}"));
            }
        }
    }

    fn new_file_ui(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.new_file.clone() else {
            return;
        };
        let detail = prompt.dir.display().to_string();
        let (submit, cancel) = name_modal(
            ctx,
            PromptText {
                id: "new_file",
                heading: "New file",
                detail: &detail,
                action: "Create",
            },
            &mut prompt.name,
            prompt.error.as_deref(),
            None,
        );
        if cancel {
            self.new_file = None;
            self.show_recent_if_empty();
            return;
        }
        self.new_file = Some(prompt);
        if submit {
            self.submit_new_file();
        }
    }

    /// Rename… for a sidebar entry: the whole name, with the part before
    /// a file's extension selected, so typing keeps the extension.
    fn begin_rename(&mut self, path: PathBuf) {
        if self.confirm.is_some()
            || self.new_file.is_some()
            || self.new_folder.is_some()
            || self.overlay_open()
        {
            return;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let stem_chars = match path.extension() {
            Some(ext) if !path.is_dir() => {
                name.chars().count() - ext.to_string_lossy().chars().count() - 1
            }
            _ => name.chars().count(),
        };
        self.recent_list = None;
        self.rename = Some(RenamePrompt {
            path,
            name,
            error: None,
            select: Some(stem_chars),
        });
    }

    fn rename_ui(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.rename.clone() else {
            return;
        };
        let detail = prompt.path.display().to_string();
        let (submit, cancel) = name_modal(
            ctx,
            PromptText {
                id: "rename",
                heading: "Rename",
                detail: &detail,
                action: "Rename",
            },
            &mut prompt.name,
            prompt.error.as_deref(),
            prompt.select.take(),
        );
        if cancel {
            self.rename = None;
            self.show_recent_if_empty();
            return;
        }
        self.rename = Some(prompt.clone());
        if !submit {
            return;
        }
        self.flush_saves();
        let snapshot = self.snapshot_move(&prompt.path);
        match rename(&prompt.path, &prompt.name) {
            Ok(new) => {
                self.rename = None;
                self.moved(&prompt.path, &new, &snapshot);
            }
            Err(e @ (inkmark_files::OpError::Exists(_) | inkmark_files::OpError::Invalid)) => {
                if let Some(prompt) = &mut self.rename {
                    // Not capitalized: the message may start with a file name.
                    prompt.error = Some(format!("Can't rename: {e}"));
                }
            }
            Err(e) => {
                self.rename = None;
                self.error = Some(format!(
                    "Couldn't rename {}: {e}",
                    display_name(&prompt.path)
                ));
            }
        }
    }

    fn move_entry(&mut self, path: PathBuf, dir: PathBuf) {
        self.flush_saves();
        let snapshot = self.snapshot_move(&path);
        match move_into(&path, &dir) {
            Ok(new) if same_file(&new, &path) => {}
            Ok(new) => self.moved(&path, &new, &snapshot),
            Err(e) => {
                self.error = Some(format!("Couldn't move {}: {e}", display_name(&path)));
            }
        }
    }

    /// Snapshot every open tab, history entry, pending jump/history, and closed
    /// tab whose path is `path` or inside it, along with each matched relative
    /// suffix beneath `path`. Asked before a rename or move changes ctime,
    /// removes `path`, or leaves symlinks dangling.
    fn snapshot_move(&self, path: &Path) -> MoveSnapshot {
        let prefix = EntryPrefix::new(path);
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                let open = tab.doc.path()?;
                let rest = prefix.strip(open)?;
                let unchanged = matches!(tab.doc.disk_status(), Ok(DiskStatus::Unchanged));
                Some((index, unchanged, rest))
            })
            .collect();
        let match_places = |places: &[Place]| -> Vec<(usize, PathBuf)> {
            places
                .iter()
                .enumerate()
                .filter_map(|(index, place)| {
                    let rest = prefix.strip(place.path.as_deref()?)?;
                    Some((index, rest))
                })
                .collect()
        };
        let back = match_places(&self.back);
        let forward = match_places(&self.forward);
        let pending_jump = self
            .pending_jump
            .as_ref()
            .and_then(|pending| prefix.strip(&pending.path));
        let pending_history_path = self
            .pending_history
            .as_ref()
            .and_then(|pending| prefix.strip(&pending.path));
        let pending_history_here = self
            .pending_history
            .as_ref()
            .and_then(|pending| prefix.strip(pending.here.path.as_deref()?));
        let closed = self
            .closed
            .iter()
            .enumerate()
            .filter_map(|(index, closed)| {
                let rest = prefix.strip(&closed.path)?;
                Some((index, rest))
            })
            .collect();
        MoveSnapshot {
            tabs,
            back,
            forward,
            pending_jump,
            pending_history_path,
            pending_history_here,
            closed,
        }
    }

    /// `old` became `new`: every tab on that path, history, pending jumps,
    /// closed tabs, the recent list, and the sidebar follow. `snapshot` is
    /// captured before the rename or move.
    fn moved(&mut self, old: &Path, new: &Path, snapshot: &MoveSnapshot) {
        let join_rest = |rest: &Path| -> PathBuf {
            if rest.as_os_str().is_empty() {
                new.to_path_buf()
            } else {
                new.join(rest)
            }
        };
        let mut session_moved = false;
        for (index, was_unchanged, rest) in &snapshot.tabs {
            if self.tabs[*index].doc.path().is_some() {
                let new_path = join_rest(rest);
                self.tabs[*index].doc.moved_to(&new_path, *was_unchanged);
                self.sync_tab_kind(*index);
                if let Some(dir) = self.recovery_dir.clone() {
                    let pending = self.tabs[*index].recovery.clone();
                    match pending {
                        None if self.tabs[*index].doc.is_dirty() => {
                            match recovery::write_file_swap(&dir, &new_path, &self.tabs[*index].doc)
                            {
                                Ok(Some(new_swap)) => {
                                    if let Some(old_swap) =
                                        self.tabs[*index].recovery_path.replace(new_swap.clone())
                                        && old_swap != new_swap
                                    {
                                        recovery::remove_swap(&old_swap);
                                    }
                                    let epoch = self.tabs[*index].doc.epoch();
                                    self.tabs[*index].recovery_epoch = epoch;
                                    self.tabs[*index].dirty_seen_epoch = epoch;
                                    self.tabs[*index].recovery_due = None;
                                    self.tabs[*index].recovery_first_dirty = None;
                                    self.clear_recovery_error();
                                }
                                Ok(None) => {
                                    self.tabs[*index].recovery_due = None;
                                    self.tabs[*index].recovery_first_dirty = None;
                                    let title = self.tabs[*index].title();
                                    self.set_recovery_error(format!(
                                        "Crash recovery skipped for {title}: file exceeds 64 MiB"
                                    ));
                                }
                                Err(e) => {
                                    self.tabs[*index].recovery_due =
                                        Some(Instant::now() + recovery::RECOVERY_RETRY_INTERVAL);
                                    let title = self.tabs[*index].title();
                                    self.set_recovery_error(format!(
                                        "Couldn't save recovery copy for {title}: {e}"
                                    ));
                                }
                            }
                        }
                        Some(PendingRecovery::File {
                            swap_path,
                            missing_on_disk,
                        }) => {
                            if let Some(entry) = recovery::read_swap(&swap_path) {
                                match recovery::write_file_swap_bytes(&dir, &new_path, &entry.body)
                                {
                                    Ok(Some(new_swap)) => {
                                        if swap_path != new_swap {
                                            recovery::remove_swap(&swap_path);
                                        }
                                        self.tabs[*index].recovery = Some(PendingRecovery::File {
                                            swap_path: new_swap.clone(),
                                            missing_on_disk,
                                        });
                                        self.tabs[*index].recovery_path = Some(new_swap);
                                        self.clear_recovery_error();
                                    }
                                    Ok(None) => {
                                        let title = self.tabs[*index].title();
                                        self.set_recovery_error(format!(
                                            "Crash recovery skipped for {title}: file exceeds 64 MiB"
                                        ));
                                    }
                                    Err(e) => {
                                        let title = self.tabs[*index].title();
                                        self.set_recovery_error(format!(
                                            "Couldn't save recovery copy for {title}: {e}"
                                        ));
                                    }
                                }
                            } else {
                                let title = self.tabs[*index].title();
                                self.set_recovery_error(format!(
                                    "Couldn't read recovery copy for {title}"
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                session_moved = true;
            }
        }
        // Places to go back to, and a jump waiting on a file, follow too.
        for (index, rest) in &snapshot.back {
            if let Some(place) = self.back.get_mut(*index) {
                place.path = Some(join_rest(rest));
            }
        }
        for (index, rest) in &snapshot.forward {
            if let Some(place) = self.forward.get_mut(*index) {
                place.path = Some(join_rest(rest));
            }
        }
        if let (Some(pending), Some(rest)) = (&mut self.pending_jump, &snapshot.pending_jump) {
            pending.path = join_rest(rest);
        }
        if let Some(pending) = &mut self.pending_history {
            if let Some(rest) = &snapshot.pending_history_path {
                pending.path = join_rest(rest);
            }
            if let Some(rest) = &snapshot.pending_history_here {
                pending.here.path = Some(join_rest(rest));
            }
        }
        self.recent.moved(old, new);
        for (index, rest) in &snapshot.closed {
            if let Some(closed) = self.closed.get_mut(*index) {
                closed.path = join_rest(rest);
                session_moved = true;
            }
        }
        if session_moved {
            self.touch_session();
        }
        for dir in [old.parent(), new.parent()].into_iter().flatten() {
            self.browser.refresh_dir(dir);
        }
        self.browser.select(new);
    }

    fn trash_ui(&mut self, ctx: &egui::Context) {
        let Some(path) = self.trash_confirm.clone() else {
            return;
        };
        let (confirm_key, cancel_key) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        let (mut confirm, mut cancel) = (confirm_key, cancel_key);
        let prefix = EntryPrefix::new(&path);
        let affected_tabs: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                tab.doc
                    .path()
                    .is_some_and(|open| prefix.strip(open).is_some())
                    .then_some(index)
            })
            .collect();
        let open_inside = !affected_tabs.is_empty();
        egui::Modal::new(egui::Id::unique("trash")).show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.heading(format!("Move “{}” to the trash?", display_name(&path)));
            ui.label("You can restore it from your file manager's trash.");
            if open_inside {
                ui.label("It's open: your text stays in the editor until you close it.");
            }
            ui.horizontal(|ui| {
                if ui.button("Move to Trash").clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if cancel {
            self.trash_confirm = None;
            self.show_recent_if_empty();
        } else if confirm {
            self.trash_confirm = None;
            self.flush_saves();
            let affected_tabs: Vec<usize> = self
                .tabs
                .iter()
                .enumerate()
                .filter_map(|(index, tab)| {
                    tab.doc
                        .path()
                        .is_some_and(|open| prefix.strip(open).is_some())
                        .then_some(index)
                })
                .collect();
            match self.trash.trash(&path) {
                Ok(()) => {
                    if let Some(dir) = path.parent() {
                        self.browser.refresh_dir(dir);
                    }
                    for index in affected_tabs {
                        if self.tabs[index].recovery.is_none() {
                            self.tabs[index].banner = Some(Banner::DiskMissing);
                        }
                        self.tabs[index].disk = Some(Banner::DiskMissing);
                    }
                }
                Err(e) => {
                    self.error = Some(format!(
                        "Couldn't move {} to the trash: {e}",
                        display_name(&path)
                    ));
                }
            }
        }
    }
}

impl App {
    /// Sidebar on the left, heading outline on the right. Each one can be
    /// hidden on its own. Hiding the sidebar leaves the outline up.
    fn editor(&mut self, ui: &mut egui::Ui) {
        let open_path = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.doc.path().map(|path| path.to_path_buf()));
        let mut dirty_paths = HashSet::new();
        for tab in &self.tabs {
            if tab.doc.is_dirty()
                && let Some(path) = tab.doc.path()
            {
                dirty_paths.insert(path.to_path_buf());
            }
        }
        let mut changed_paths = HashSet::new();
        let mut missing_paths = HashSet::new();
        for tab in &self.tabs {
            if let Some(path) = tab.doc.path() {
                match tab.disk {
                    Some(Banner::DiskChanged) => {
                        changed_paths.insert(path.to_path_buf());
                    }
                    Some(Banner::DiskMissing) => {
                        missing_paths.insert(path.to_path_buf());
                    }
                    Some(Banner::Recovery) | None => {}
                }
            }
        }
        self.browser.set_current(open_path);
        self.browser.set_dirty(&dirty_paths);
        self.browser.set_changed(&changed_paths);
        self.browser.set_missing(&missing_paths);
        if !self.sidebar.visible {
            self.browser.poll_listings(ui.ctx());
        }
        let rect = ui.available_rect_before_wrap();
        let gap = outline::GAP;
        let wanted = self.sidebar.visible.then_some(
            self.sidebar
                .width
                .clamp(sidebar::MIN_WIDTH, sidebar::MAX_WIDTH),
        );
        let outline_wanted = self
            .layout
            .outline_visible
            .then_some(self.layout.outline_width);
        let (sidebar_w, outline_w) = outline::column_widths(rect.width(), wanted, outline_wanted);
        let mut cursor = rect.left();
        if self.sidebar.visible {
            let left = Rect::from_min_max(rect.min, pos2(cursor + sidebar_w, rect.bottom()));
            cursor = left.right();
            let mut output = BrowserOutput::default();
            let root = self.browser.root().to_path_buf();
            let show_all = self.browser.show_all();
            let modal = self.modal_open();
            // The bar reads the live table. Clone so the sidebar can borrow
            // `search` mutably while it still has the chords.
            let search_keys = self.search.is_open().then(|| self.keys.clone());
            let (hit, closed) = ui
                .scope_builder(UiBuilder::new().max_rect(left), |ui| {
                    let bar = if let Some(keys) = &search_keys {
                        Some(self.search.show_bar(ui, &root, show_all, modal, keys))
                    } else {
                        None
                    };
                    let body_top = bar.as_ref().map(|bar| bar.body_top).unwrap_or(left.top());
                    let body = Rect::from_min_max(
                        pos2(left.left(), body_top.min(left.bottom())),
                        left.max,
                    );
                    let mut hit = None;
                    ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
                        if bar.as_ref().is_some_and(|bar| bar.showing_results) {
                            self.browser.poll_listings(ui.ctx());
                            hit = self.search.show_results(ui);
                        } else {
                            output = self.browser.show(ui);
                        }
                    });
                    let mut opened = hit;
                    let mut closed = false;
                    if let Some(bar) = bar {
                        closed = bar.closed;
                        if opened.is_none() {
                            opened = bar.open;
                        }
                    }
                    (opened, closed)
                })
                .inner;
            self.apply_browser(&output);
            if output.search {
                self.open_folder_search(ui.ctx());
            }
            if let Some(hit) = hit {
                self.open_search_hit(hit);
            }
            if closed {
                self.search.close();
                if let Some(tab) = self.tabs.get(self.active) {
                    let focus = tab.focus;
                    self.focus_pane(ui.ctx(), focus);
                }
            }
            let handle =
                Rect::from_min_max(pos2(cursor, rect.top()), pos2(cursor + gap, rect.bottom()));
            cursor = handle.right();
            let handle_resp = ui.interact(
                handle,
                egui::Id::unique("sidebar_split"),
                egui::Sense::drag(),
            );
            if handle_resp.hovered() || handle_resp.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if handle_resp.dragged() {
                self.sidebar.width = (self.sidebar.width + handle_resp.drag_delta().x)
                    .clamp(sidebar::MIN_WIDTH, sidebar::MAX_WIDTH);
            }
            // The pointer can move for many frames. Store the width once, on release.
            if handle_resp.drag_stopped() {
                self.sidebar.save();
            }
            // The gap would otherwise show the window's clear color.
            let colors = theme::current(ui.ctx());
            ui.painter().rect_filled(handle, 0.0, colors.background);
            ui.painter().vline(
                handle.center().x,
                handle.y_range(),
                Stroke::new(1.0, colors.divider),
            );
        }

        let panes_right = if outline_w > 1.0 {
            rect.right() - outline_w - gap
        } else {
            rect.right()
        };
        let panes = Rect::from_min_max(pos2(cursor, rect.top()), pos2(panes_right, rect.bottom()));
        // The panes mirror the caret while they draw. A click is applied
        // after that, so both panes end the frame on the heading.
        if panes.width() > 1.0 && self.tabs.is_empty() {
            ui.scope_builder(UiBuilder::new().max_rect(panes), |ui| {
                self.empty_pane(ui);
            });
        } else if panes.width() > 1.0 {
            let mut tab_events = Vec::new();
            ui.scope_builder(UiBuilder::new().max_rect(panes), |ui| {
                if self.tabs.len() > 1 {
                    let full = ui.max_rect();
                    let strip = Rect::from_min_max(
                        full.min,
                        pos2(full.right(), (full.top() + tabs::HEIGHT).min(full.bottom())),
                    );
                    let body = Rect::from_min_max(pos2(full.left(), strip.bottom()), full.max);
                    let items = self.tab_strip_items();
                    tab_events = ui
                        .scope_builder(UiBuilder::new().max_rect(strip), |ui| {
                            tabs::show(ui, &items)
                        })
                        .inner;
                    if body.height() > 1.0 {
                        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| self.panes(ui));
                    }
                } else {
                    self.panes(ui);
                }
            });
            self.apply_tab_events(tab_events);
        }
        if outline_w > 1.0 {
            let divider = Rect::from_min_max(
                pos2(panes_right, rect.top()),
                pos2(panes_right + gap, rect.bottom()),
            );
            let outline_rect = Rect::from_min_max(pos2(divider.right(), rect.top()), rect.max);
            let handle_resp = ui.interact(
                divider,
                egui::Id::unique("outline_split"),
                egui::Sense::drag(),
            );
            if handle_resp.hovered() || handle_resp.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if handle_resp.drag_started() {
                // Start from the width on screen. The stored width can be
                // larger when the window has shrunk the outline to fit.
                self.outline_drag_from = Some(outline_w);
            }
            if handle_resp.dragged()
                && let Some(origin) = self.outline_drag_from
                && let Some(total) = handle_resp.total_drag_delta()
            {
                // The whole movement since the press, so dragging past the
                // minimum and back keeps the edge with the pointer.
                self.layout.drag_outline(origin, total.x);
            }
            if handle_resp.drag_stopped() {
                self.outline_drag_from = None;
                self.remember_layout();
            }
            let colors = theme::current(ui.ctx());
            ui.painter().rect_filled(divider, 0.0, colors.background);
            ui.painter().vline(
                divider.center().x,
                divider.y_range(),
                Stroke::new(1.0, colors.divider),
            );
            if self.tabs.is_empty() {
                self.outline.clear();
            } else {
                // Field borrow: `tab()` would take all of `self`, and the
                // outline is borrowed beside the document.
                let tab = &self.tabs[self.active];
                if let Some(parse) = tab.parse() {
                    self.outline
                        .refresh(tab.id, parse.revision(), &tab.doc, parse.output());
                } else {
                    self.outline.clear();
                }
            }
            let caret = self
                .tabs
                .get(self.active)
                .map(|tab| tab.selection().head)
                .unwrap_or(0);
            let clicked = ui
                .scope_builder(UiBuilder::new().max_rect(outline_rect), |ui| {
                    outline::show(ui, self.outline.rows(), caret)
                })
                .inner;
            if let Some(offset) = clicked
                && !self.tabs.is_empty()
            {
                let here = self.here();
                self.jump_to(offset);
                self.remember(here);
                let focus = self.tab().focus;
                self.focus_pane(ui.ctx(), focus);
            }
        }
    }

    fn tab_strip_items(&self) -> Vec<tabs::Item> {
        self.tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| tabs::Item {
                id: tab.id,
                title: tab.title(),
                dirty: tab.doc.is_dirty(),
                changed: matches!(tab.disk, Some(Banner::DiskChanged)),
                missing: matches!(tab.disk, Some(Banner::DiskMissing)),
                active: index == self.active,
                preview: tab.preview,
            })
            .collect()
    }

    fn apply_tab_events(&mut self, events: Vec<tabs::Event>) {
        for event in events {
            match event {
                tabs::Event::Activate(index) => self.activate(index),
                tabs::Event::Close(index) => self.close_tab(index),
            }
        }
    }

    /// A folder-search row. The same file selects the match; another file
    /// opens in the preview tab, or a pinned tab when `pin` is set. The
    /// match is selected in the tab that open lands in.
    fn open_search_hit(&mut self, hit: SearchChoice) {
        let SearchChoice { open, pin } = hit;
        let (path, jump) = match open {
            SearchOpen::File(path) => (path, None),
            SearchOpen::Match { path, range, text } => (path, Some(Jump::Select { range, text })),
        };
        if !self.tabs.is_empty()
            && self
                .tab()
                .doc
                .path()
                .is_some_and(|open| same_file(open, &path))
        {
            if pin {
                self.tab_mut().preview = false;
            }
            let Some(Jump::Select { range, text }) = jump else {
                return;
            };
            // Field borrow, so `search` and the document are borrowed together.
            let located = self
                .search
                .locate(&self.tabs[self.active].doc, range, &text);
            let Some(range) = located else {
                return;
            };
            let here = self.here();
            self.show_match(Selection {
                anchor: range.start,
                head: range.end,
            });
            self.remember(here);
            return;
        }
        self.open_tab(path.clone(), pin);
        if let Some(jump) = jump {
            self.remember_open(path, Some(jump), None);
        }
    }

    fn apply_browser(&mut self, output: &BrowserOutput) {
        if output.open_folder {
            self.spawn_dialog(DialogKind::Folder);
        }
        if let Some(open) = &output.open_file {
            self.open_tab(open.path.clone(), open.pin);
        }
        if output.new_file {
            self.begin_new_file();
        }
        if output.new_folder {
            self.begin_new_folder();
        }
        if let Some(path) = &output.rename {
            self.begin_rename(path.clone());
        }
        if let Some(path) = &output.trash
            && self.confirm.is_none()
        {
            self.trash_confirm = Some(path.clone());
        }
        if let Some(path) = &output.move_to {
            self.spawn_dialog(DialogKind::MoveTo(path.clone()));
        }
        if let Some((path, dir)) = &output.dropped {
            self.move_entry(path.clone(), dir.clone());
        }
    }

    fn show_hint(&mut self, hint: impl Into<String>) {
        self.hint = Some((hint.into(), Instant::now()));
    }

    /// Follows the link at `at` in the open document (Ctrl+click).
    /// Another file opens in the preview tab.
    #[cfg(test)]
    fn follow(&mut self, at: usize) {
        self.follow_link(at, false);
    }

    /// Follows the link at `at`. `pin` opens another file in a new pinned tab.
    fn follow_link(&mut self, at: usize, pin: bool) {
        let link = {
            let tab = self.tab();
            let Some(parse) = tab.parse() else {
                return;
            };
            inkmark_parse::link_at(&tab.doc, parse.output(), at)
        };
        let Some(link) = link else {
            return;
        };
        let here = self.here();
        let dest = match link {
            inkmark_parse::Link::Footnote(label) => {
                self.pin_if(pin);
                let offset = {
                    let tab = self.tab();
                    tab.parse().and_then(|parse| {
                        inkmark_parse::footnote_offset(&tab.doc, parse.output(), &label)
                    })
                };
                match offset {
                    Some(offset) => {
                        self.remember(here);
                        self.jump_to(offset);
                    }
                    None => self.show_hint(format!("No note [^{label}] in this file")),
                }
                return;
            }
            inkmark_parse::Link::Dest(dest) => dest,
        };
        let open_path = self.tab().doc.path().map(Path::to_path_buf);
        let parent = open_path
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let base = parent.unwrap_or_else(|| self.browser.root().to_path_buf());
        match links::resolve(&dest, &base) {
            links::Target::External(url) => self.open_external(url),
            links::Target::Document(path) => {
                self.open_external(path);
            }
            links::Target::Anchor(anchor) => {
                self.pin_if(pin);
                if self.jump_to_anchor(&anchor) {
                    self.remember(here);
                }
            }
            links::Target::File { path, anchor }
                if open_path
                    .as_deref()
                    .is_some_and(|open| same_file(open, &path)) =>
            {
                self.pin_if(pin);
                if anchor.is_none_or(|a| self.jump_to_anchor(&a)) {
                    self.remember(here);
                }
            }
            links::Target::File { path, anchor } => match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    let jump = anchor.map(Jump::Anchor);
                    let open_result = self.open_tab_checked(path.clone(), pin);
                    if self.open_landed(&path).is_some() {
                        self.remember_open(path, jump, Some((here, Travel::Follow)));
                    } else if let Err(err) = open_result
                        && is_preview_fallback_error(&err)
                        && let Some(external) = links::external_fallback(&path)
                    {
                        self.error = None;
                        self.open_external(external);
                    }
                }
                Ok(_) => self.show_hint(format!("{} isn't a regular file", display_name(&path))),
                Err(_) => self.show_hint(format!("{} doesn't exist", display_name(&path))),
            },
            links::Target::Refused(reason) => self.show_hint(reason),
        }
    }

    /// Where the caret is now, as a place to come back to.
    fn here(&self) -> Place {
        let path = self.tab().doc.path().map(Path::to_path_buf);
        Place {
            path,
            offset: self.selection().head,
        }
    }

    /// Records `here` before following a link: a new path forward, so the
    /// places gone back from are dropped.
    fn remember(&mut self, here: Place) {
        self.back.push(here);
        self.forward.clear();
    }

    /// Alt+Left: back to where the last followed link was clicked.
    fn go_back(&mut self) {
        if let Some(place) = self.back.pop() {
            self.travel(Travel::Back(place));
        }
    }

    /// Alt+Right: forward again to where Alt+Left came from.
    fn go_forward(&mut self) {
        if let Some(place) = self.forward.pop() {
            self.travel(Travel::Forward(place));
        }
    }

    /// Goes to a place from the history. The history changes only once the
    /// place is reached: in this file, now; in another, once it's open.
    fn travel(&mut self, travel: Travel) {
        let here = self.here();
        let (Travel::Back(place) | Travel::Forward(place)) = travel.clone() else {
            return;
        };
        let open = self.tab().doc.path().map(Path::to_path_buf);
        let same_as_open = |path: &Path| open.as_deref().is_some_and(|open| same_file(open, path));
        match &place.path {
            // Gone since (deleted, or moved by another program): say so,
            // and keep the place, rather than open an empty file there.
            Some(path) if !same_as_open(path) && !path.exists() => {
                self.show_hint(format!("{} no longer exists", display_name(path)));
                self.unwind(travel);
            }
            Some(path) if !same_as_open(path) => {
                let path = path.clone();
                let offset = place.offset;
                self.request_open(path.clone());
                if self.open_landed(&path).is_some() {
                    self.remember_open(path, Some(Jump::Offset(offset)), Some((here, travel)));
                } else {
                    self.unwind(travel);
                }
            }
            _ => {
                self.commit(here, travel);
                self.jump_to(place.offset);
            }
        }
    }

    /// The history after reaching a place, coming from `here`.
    fn commit(&mut self, here: Place, travel: Travel) {
        match travel {
            Travel::Follow => self.remember(here),
            Travel::Back(_) => self.forward.push(here),
            Travel::Forward(_) => self.back.push(here),
        }
    }

    /// The place didn't get reached: it goes back on its stack.
    fn unwind(&mut self, travel: Travel) {
        match travel {
            Travel::Follow => {}
            Travel::Back(place) => self.back.push(place),
            Travel::Forward(place) => self.forward.push(place),
        }
    }

    /// The tab `open_tab` just activated, when its file is `path`.
    fn open_landed(&self, path: &Path) -> Option<u64> {
        let tab = self.tabs.get(self.active)?;
        tab.doc
            .path()
            .is_some_and(|open| same_file(open, path))
            .then_some(tab.id)
    }

    /// Records a jump and a history change against the tab that opened
    /// `path`. Does nothing when that open did not land there.
    fn remember_open(
        &mut self,
        path: PathBuf,
        jump: Option<Jump>,
        history: Option<(Place, Travel)>,
    ) {
        let Some(tab) = self.open_landed(&path) else {
            return;
        };
        if let Some(jump) = jump {
            self.pending_jump = Some(PendingJump {
                tab,
                path: path.clone(),
                jump,
            });
        }
        if let Some((here, travel)) = history {
            self.pending_history = Some(PendingHistory {
                tab,
                path,
                here,
                travel,
            });
        }
    }

    /// Settles a history change waiting on an open: done once that tab
    /// exists with the file it was opened for, even if another tab is
    /// showing. Undone if that tab is gone or its file changed.
    fn settle_history(&mut self) {
        let Some(pending) = self.pending_history.clone() else {
            return;
        };
        let Some(index) = self.index_of_tab(pending.tab) else {
            if self.confirm.is_none() {
                self.pending_history = None;
                self.unwind(pending.travel);
            }
            return;
        };
        if !self.tabs[index]
            .doc
            .path()
            .is_some_and(|open| same_file(open, &pending.path))
        {
            if self.confirm.is_none() {
                self.pending_history = None;
                self.unwind(pending.travel);
            }
            return;
        }
        self.pending_history = None;
        self.commit(pending.here, pending.travel);
    }

    fn jump_to_anchor(&mut self, anchor: &str) -> bool {
        self.jump_to_anchor_in(self.active, anchor)
    }

    fn jump_to_anchor_in(&mut self, index: usize, anchor: &str) -> bool {
        let offset = {
            let tab = &self.tabs[index];
            tab.parse()
                .and_then(|parse| inkmark_parse::heading_offset(&tab.doc, parse.output(), anchor))
        };
        match offset {
            Some(offset) => {
                self.jump_to_in(index, offset);
                true
            }
            None => {
                self.show_hint(format!("No heading #{anchor} in this file"));
                false
            }
        }
    }

    /// Puts the caret at `offset`, scrolled into view. Both panes: a
    /// Ctrl+click lands here before its release moves focus to the clicked
    /// pane, whose caret is then mirrored to the other.
    fn jump_to(&mut self, offset: usize) {
        self.jump_to_in(self.active, offset);
    }

    fn jump_to_in(&mut self, index: usize, offset: usize) {
        let tab = &mut self.tabs[index];
        let caret = inkmark_buffer::Selection::caret(clamp_offset(&tab.doc, offset));
        tab.code.set_selection(caret);
        if let Some(live) = tab.live_mut() {
            live.set_selection(caret);
        }
    }

    /// Applies a jump waiting on the tab an open landed in, once that tab's
    /// parse has settled. Another tab being on screen does not drop it.
    /// Dropped if that tab is gone or its file changed.
    fn apply_pending_jump(&mut self) {
        let Some(pending) = self.pending_jump.clone() else {
            return;
        };
        let Some(index) = self.index_of_tab(pending.tab) else {
            if self.confirm.is_none() {
                self.pending_jump = None;
            }
            return;
        };
        if !self.tabs[index]
            .doc
            .path()
            .is_some_and(|open| same_file(open, &pending.path))
        {
            if self.confirm.is_none() {
                self.pending_jump = None;
            }
            return;
        }
        // A background tab is not drawn, so this is what accepts its parse.
        let (wait, settled) = {
            let tab = &mut self.tabs[index];
            match &mut tab.kind {
                TabKind::Markdown { parse, .. } => {
                    let wait = parse.update(&tab.doc);
                    (wait, parse.is_settled())
                }
                TabKind::PlainText { .. } => (None, true),
            }
        };
        if let Some(wait) = wait {
            self.ctx.request_repaint_after(wait);
        }
        if !settled {
            return;
        }
        self.pending_jump = None;
        match pending.jump {
            Jump::Anchor(anchor) => {
                self.jump_to_anchor_in(index, &anchor);
            }
            Jump::Offset(offset) => {
                self.jump_to_in(index, offset);
            }
            Jump::Select { range, text } => {
                // Field borrow, so `search` and the document are borrowed together.
                let located = self.search.locate(&self.tabs[index].doc, range, &text);
                if let Some(range) = located {
                    self.show_match_in(
                        index,
                        Selection {
                            anchor: range.start,
                            head: range.end,
                        },
                    );
                }
            }
        }
    }

    /// Opens an `http(s)` or `mailto` link, or a safe local document, in the
    /// default app.
    fn open_external(&mut self, target: impl AsRef<std::ffi::OsStr>) {
        let target = target.as_ref();
        // Defense in depth: external URLs start with a scheme and local
        // documents are canonicalized, so a leading `-` is never valid.
        if !is_safe_external_target(target) {
            self.show_hint(format!(
                "Refused to open {}: starts with '-'",
                Path::new(target).display()
            ));
            return;
        }
        #[cfg(test)]
        {
            self.opened_urls.push(target.to_string_lossy().into_owned());
        }
        #[cfg(not(test))]
        match std::process::Command::new("xdg-open").arg(target).spawn() {
            // Reaped on a thread so it doesn't linger as a zombie.
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(e) => {
                self.error = Some(format!(
                    "Couldn't open {}: {e}",
                    Path::new(target).display()
                ));
            }
        }
    }

    /// The tab on screen parses. So does a tab whose jump is still waiting
    /// on its parse. Every other worker sleeps, and after a pause its
    /// in-flight job is dropped.
    fn sync_parsers(&mut self) {
        let pending = self.pending_jump.as_ref().map(|jump| jump.tab);
        let active = self.active;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let awake = index == active || Some(tab.id) == pending;
            if let Some(parse) = tab.parse_mut() {
                parse.set_awake(awake);
                if !awake {
                    parse.park_if_idle();
                }
            }
            tab.changes.set_awake(index == active);
        }
    }

    fn update_active_changes(&mut self, ctx: &egui::Context) {
        let tab = self.tab_mut();
        if let Some(wait) = tab.changes.update(&tab.doc) {
            ctx.request_repaint_after(wait);
        }
    }

    fn share_images(&mut self, ctx: &egui::Context) {
        if self.images.is_none() {
            self.images = Some(inkmark_view::ImageCache::new(ctx));
        }
        let Some(cache) = self.images.clone() else {
            return;
        };
        if let Some(id) = self.tabs.get(self.active).map(|tab| tab.id) {
            cache.set_active(id);
        }
        for tab in &mut self.tabs {
            let id = tab.id;
            if let Some(live) = tab.live_mut() {
                live.share_images(cache.clone(), id);
            }
        }
    }

    /// The tab closed or its file was replaced. Its images are dropped
    /// unless another open tab is showing them.
    fn forget_tab_images(&self, id: u64) {
        if let Some(cache) = &self.images {
            cache.release_user(id);
        }
    }

    /// Estimated shaped-line bytes kept across every tab (both copies of
    /// the source, plus the glyphs). Past this, tabs that are not showing
    /// drop their line caches first. The tab on screen keeps its own, so
    /// switching back to it is still a paint.
    const LINE_CACHE_BUDGET: usize = 8 * 1024 * 1024;

    fn trim_background_line_caches(&mut self) {
        self.trim_background_line_caches_over(Self::LINE_CACHE_BUDGET);
    }

    fn trim_background_line_caches_over(&mut self, budget: usize) {
        let total: usize = self
            .tabs
            .iter()
            .map(|tab| {
                tab.code.cached_line_bytes() + tab.live().map_or(0, |live| live.cached_line_bytes())
            })
            .sum();
        if total <= budget {
            return;
        }
        let active = self.active;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if index == active {
                continue;
            }
            tab.code.release_line_cache();
            if let Some(live) = tab.live_mut() {
                live.release_line_cache();
            }
        }
    }

    fn panes(&mut self, ui: &mut egui::Ui) {
        self.sync_parsers();
        self.share_images(ui.ctx());
        let ctx = ui.ctx().clone();
        let hint = self.tab_mut().live_mut().and_then(|live| live.take_hint());
        if let Some(hint) = hint {
            self.show_hint(hint);
        }
        // Ctrl+clicks from the last frame, now that the click is over.
        let followed = {
            let tab = self.tab_mut();
            let live_follow = tab.live_mut().and_then(|live| live.take_follow());
            let code_follow = tab.code.take_follow();
            if tab.is_plain_text() {
                None
            } else {
                live_follow.or(code_follow)
            }
        };
        if let Some(click) = followed {
            self.follow_link(click.at, click.pin);
        }
        self.settle_history();
        self.apply_pending_jump();
        if let Some((_, shown)) = &self.hint {
            let shown = *shown;
            if let Some(left) = os_theme::time_left(shown, HINT_TIME) {
                ctx.request_repaint_after(left);
            } else {
                self.hint = None;
            }
        }
        self.update_active_changes(&ctx);
        if self.tab().is_plain_text() {
            let tab = self.tab_mut();
            let Tab {
                doc, code, changes, ..
            } = tab;
            code.show(ui, doc, None, Some(changes.changes()));
            if let Some(wait) = changes.update(doc) {
                ctx.request_repaint_after(wait);
            }
            if tab.code.has_focus(&ctx) {
                tab.focus = Pane::Code;
            }
            let _ = tab.code.take_scrolled();
            if !tab.is_read_only()
                && !tab.doc.is_dirty()
                && tab.recovery.is_none()
                && plain_text_read_only_for_doc(&tab.doc) == Some(true)
            {
                let active = self.active;
                self.sync_tab_kind(active);
            }
            return;
        }
        match self.mode {
            Mode::Code => {
                let tab = self.tab_mut();
                let Tab {
                    doc,
                    code,
                    kind,
                    changes,
                    ..
                } = tab;
                let TabKind::Markdown { parse, .. } = kind else {
                    unreachable!("read-only tab returned early");
                };
                code.show(ui, doc, Some(parse), Some(changes.changes()));
                if let Some(wait) = changes.update(doc) {
                    ctx.request_repaint_after(wait);
                }
            }
            Mode::Live => {
                let tab = self.tab_mut();
                let Tab {
                    doc, kind, changes, ..
                } = tab;
                let TabKind::Markdown { parse, live } = kind else {
                    unreachable!("read-only tab returned early");
                };
                live.show(ui, doc, Some(parse), Some(changes.changes()));
                if let Some(wait) = changes.update(doc) {
                    ctx.request_repaint_after(wait);
                }
            }
            Mode::Split => {
                let rect = ui.available_rect_before_wrap();
                let fraction = self.layout.split_fraction(rect.width());
                let mid = layout::split_mid(rect.left(), rect.width(), fraction);
                let half = layout::SPLIT_GAP / 2.0;
                let left = Rect::from_min_max(rect.min, pos2(mid - half, rect.bottom()));
                let right = Rect::from_min_max(pos2(mid + half, rect.top()), rect.max);
                ui.scope_builder(UiBuilder::new().max_rect(left), |ui| {
                    let tab = self.tab_mut();
                    let Tab {
                        doc,
                        code,
                        kind,
                        changes,
                        ..
                    } = tab;
                    let TabKind::Markdown { parse, .. } = kind else {
                        unreachable!("read-only tab returned early");
                    };
                    code.show(ui, doc, Some(parse), Some(changes.changes()));
                });
                if self.tab().doc.epoch() != self.tab().changes.epoch() {
                    self.update_active_changes(&ctx);
                }
                ui.scope_builder(UiBuilder::new().max_rect(right), |ui| {
                    let tab = self.tab_mut();
                    let Tab {
                        doc, kind, changes, ..
                    } = tab;
                    let TabKind::Markdown { parse, live } = kind else {
                        unreachable!("read-only tab returned early");
                    };
                    live.show(ui, doc, Some(parse), Some(changes.changes()));
                });
                if self.tab().doc.epoch() != self.tab().changes.epoch() {
                    self.update_active_changes(&ctx);
                }
                let hit_half = layout::SPLIT_HIT / 2.0;
                let hit = Rect::from_min_max(
                    pos2(mid - hit_half, rect.top()),
                    pos2(mid + hit_half, rect.bottom()),
                );
                let handle = ui.interact(hit, egui::Id::unique("pane_split"), egui::Sense::drag());
                if handle.hovered() || handle.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if handle.drag_started() {
                    self.split_drag_from = Some(mid);
                }
                if handle.dragged()
                    && let Some(origin) = self.split_drag_from
                    && let Some(total) = handle.total_drag_delta()
                {
                    // Move the line by how far the pointer has traveled, so
                    // a grab off its center does not jump. The fraction is
                    // of the area beside the gap. A narrow window draws a
                    // closer split and leaves this value stored.
                    self.layout
                        .drag_split(rect.left(), rect.width(), origin, total.x);
                }
                if handle.drag_stopped() {
                    self.split_drag_from = None;
                    self.remember_layout();
                }
                ui.painter().vline(
                    mid,
                    rect.y_range(),
                    Stroke::new(2.0, theme::current(ui.ctx()).divider),
                );
            }
        }

        // Clicking into a pane moves focus there too.
        let mode = self.mode;
        {
            let tab = self.tab_mut();
            let Tab {
                doc,
                code,
                kind,
                focus,
                ..
            } = tab;
            let TabKind::Markdown { parse, live } = kind else {
                unreachable!("read-only tab returned early");
            };
            if code.has_focus(&ctx) {
                *focus = Pane::Code;
            } else if live.has_focus(&ctx) {
                *focus = Pane::Live;
            }
            // The other pane mirrors the caret and follows the scroll position.
            let (code_scrolled, live_scrolled) = (code.take_scrolled(), live.take_scrolled());
            let parse = parse.output();
            match *focus {
                Pane::Code => live.mirror_selection(code.selection()),
                Pane::Live => code.mirror_selection(live.selection()),
            }
            if mode == Mode::Split && parse.map.len() == doc.len() {
                if code_scrolled {
                    let pos = code.scroll_pos();
                    live.set_scroll_pos(doc, parse, pos);
                    ctx.request_repaint();
                } else if live_scrolled {
                    let pos = live.scroll_pos(doc, parse);
                    code.set_scroll_pos(pos);
                    ctx.request_repaint();
                }
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(m) = &mut self.measure {
            m.input(raw_input);
        }
    }

    #[cfg(feature = "glow")]
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.saves.flush();
        if self.zoom_save_due.is_some() {
            self.remember_layout();
        }
    }

    #[cfg(not(feature = "glow"))]
    fn on_exit(&mut self) {
        let _ = self.saves.flush();
        if self.zoom_save_due.is_some() {
            self.remember_layout();
        }
    }
}

impl App {
    /// One frame of the whole app. Separate from `eframe::App::ui` so tests
    /// drive exactly this, without a real window.
    fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if std::mem::take(&mut self.refocus_pane) && !self.tabs.is_empty() {
            let pane = self.tab().focus;
            self.focus_pane(&ctx, pane);
        }
        self.os_theme.poll(&ctx);
        self.note_session(&ctx);
        self.poll_saves();
        self.handle_shortcuts(&ctx);
        self.handle_zoom_gestures(&ctx);
        self.poll_dialog(&ctx);
        self.poll_export(&ctx);
        self.poll_print(&ctx);
        self.check_disk(&ctx);
        self.guard_close(&ctx);
        // Dialogs take the keyboard before the panes see it.
        self.recent_ui(&ctx);
        self.keys_ui(&ctx);
        self.syntax_ui(&ctx);
        self.palette_ui(&ctx);
        self.hold_focus_for_dialogs(&ctx);

        let show_banner = self.error.is_some()
            || self.print_fallback.is_some()
            || self
                .tabs
                .get(self.active)
                .is_some_and(|tab| tab.banner.is_some());
        if show_banner {
            egui::Panel::top("banner").show(ui, |ui| self.banner_ui(ui));
        }
        egui::Panel::bottom("status").show(ui, |ui| self.status_ui(ui));
        if self.find_open && !self.tabs.is_empty() {
            self.find_history_keys(&ctx);
            let selection = self.selection();
            let modal = self.modal_open();
            let read_only = self.tab().is_read_only();
            let step = {
                let tab = self.tab_mut();
                egui::Panel::bottom("find")
                    .show(ui, |ui| {
                        tab.find.show(ui, &mut tab.doc, selection, modal, read_only)
                    })
                    .inner
            };
            if step.closed {
                self.find_open = false;
                let focus = self.tab().focus;
                self.focus_pane(&ctx, focus);
            }
            if let Some(sel) = step.selection {
                self.show_match(sel);
            }
        }
        if self.goto.is_open() && !self.tabs.is_empty() {
            let line_count = self.tab().doc.line_count();
            let modal = self.modal_open();
            let step = {
                let goto = &mut self.goto;
                egui::Panel::bottom("goto")
                    .show(ui, |ui| goto.show(ui, line_count, modal))
                    .inner
            };
            if let Some(line) = step.line {
                let here = self.here();
                let offset = self.tab().doc.line_to_byte(line);
                self.jump_to(offset);
                self.remember(here);
                let focus = self.tab().focus;
                self.focus_pane(&ctx, focus);
            } else if step.closed {
                let focus = self.tab().focus;
                self.focus_pane(&ctx, focus);
            }
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| self.editor(ui));
        // After the sidebar, so New file opens the prompt on the click's frame.
        self.new_file_ui(&ctx);
        self.new_folder_ui(&ctx);
        self.rename_ui(&ctx);
        self.trash_ui(&ctx);
        self.confirm_ui(&ctx);
        self.sync_dirty_buffers(&ctx);
        self.update_title(&ctx);
        self.measure_step(&ctx);
        self.trim_background_line_caches();
        self.pin_edited_preview();
        self.finish_keys_focus(&ctx);
    }
}

impl App {
    fn measure_step(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() {
            return;
        }
        let settled = self.tab().parse().is_none_or(|parse| parse.is_settled());
        let saving = self.saves.has_pending();
        let lines = self.tab().doc.line_count();
        let Some(m) = self.measure.as_mut() else {
            return;
        };
        let step = m.frame(ctx, settled, saving, lines);
        match step {
            measure::Step::Idle => {}
            measure::Step::ScrollTo(line) => {
                let pos = inkmark_view::ScrollPos { line, frac: 0.0 };
                let tab = self.tab_mut();
                tab.code.set_scroll_pos(pos);
                if let TabKind::Markdown { parse, live } = &mut tab.kind {
                    live.set_scroll_pos(&tab.doc, parse.output(), pos);
                }
            }
            measure::Step::Caret(pane) => {
                let pane = match pane {
                    measure::Pane::Code => Pane::Code,
                    measure::Pane::Live => Pane::Live,
                };
                // The middle of a line in the middle of the document.
                let at = {
                    let doc = &self.tab().doc;
                    let line = doc.line_count() / 2;
                    let range = doc.line_range(line);
                    let mut at = (range.start + range.end) / 2;
                    while !doc.is_char_boundary(at) {
                        at += 1;
                    }
                    at
                };
                self.tab_mut().focus = pane;
                self.jump_to(at);
                self.focus_pane(ctx, pane);
            }
            measure::Step::Save => {
                let started = std::time::Instant::now();
                self.save();
                if let Some(m) = &mut self.measure {
                    m.saved(started.elapsed());
                }
            }
            measure::Step::Quit => {
                self.close_allowed = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }
}

/// The action's description, and its chord when one is bound.
fn binding_tip(keys: &keys::KeyMap, action: Action) -> String {
    let chord = keys.shortcut_text(action);
    if chord.is_empty() {
        action.description().to_owned()
    } else {
        format!("{} ({chord})", action.description())
    }
}

/// Two paths that name one file. A missing file is the nearest existing
/// ancestor's canonical path plus the unresolved suffix, so `sub/../draft.md`
/// and `draft.md` are the same file before either exists.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    normalized_path(a) == normalized_path(b)
}

struct MoveSnapshot {
    tabs: Vec<(usize, bool, PathBuf)>,
    back: Vec<(usize, PathBuf)>,
    forward: Vec<(usize, PathBuf)>,
    pending_jump: Option<PathBuf>,
    pending_history_path: Option<PathBuf>,
    pending_history_here: Option<PathBuf>,
    closed: Vec<(usize, PathBuf)>,
}

/// Matches paths that are `base` or inside it. When `base` is a symlink,
/// matches only paths opened through that symlink entry itself, never paths
/// opened directly on its target.
enum EntryPrefix {
    Symlink(PathBuf),
    Target(PathBuf),
}

impl EntryPrefix {
    fn new(base: &Path) -> Self {
        if is_symlink(base) {
            Self::Symlink(normalized_entry_path(base))
        } else {
            Self::Target(normalized_path(base))
        }
    }

    fn strip(&self, path: &Path) -> Option<PathBuf> {
        match self {
            Self::Target(base_norm) => normalized_path(path)
                .strip_prefix(base_norm)
                .ok()
                .map(Path::to_path_buf),
            Self::Symlink(base_entry) => strip_symlink_entry_prefix(path, base_entry),
        }
    }
}

fn is_symlink(path: &Path) -> bool {
    let trimmed = path.components().as_path();
    std::fs::symlink_metadata(trimmed).is_ok_and(|m| m.file_type().is_symlink())
}

/// Canonicalize `path`'s parent directory while keeping its final component
/// literal, so a symlink entry is identified by its own location rather than
/// its target.
fn normalized_entry_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let collapsed = collapse_dots(&absolute);
    match (collapsed.parent(), collapsed.file_name()) {
        (Some(parent), Some(name)) => normalized_path(parent).join(name),
        _ => collapsed,
    }
}

fn strip_symlink_entry_prefix(path: &Path, base_entry: &Path) -> Option<PathBuf> {
    let base_name = base_entry.file_name()?;
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let collapsed = collapse_dots(&absolute);
    let mut tail = Vec::new();
    let mut cursor = collapsed.as_path();
    loop {
        if cursor.file_name() == Some(base_name) && normalized_entry_path(cursor) == base_entry {
            let mut rest = PathBuf::new();
            for part in tail.iter().rev() {
                rest.push(part);
            }
            return Some(rest);
        }
        let name = cursor.file_name()?;
        tail.push(name);
        let parent = cursor.parent()?;
        if parent == cursor {
            return None;
        }
        cursor = parent;
    }
}

/// `path` canonicalized when it exists, or with `.` and `..` collapsed and
/// the longest existing prefix canonicalized plus the missing tail unchanged.
pub(crate) fn normalized_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let collapsed = collapse_dots(&absolute);
    let mut missing = Vec::new();
    let mut cursor = collapsed.as_path();
    loop {
        if cursor.as_os_str().is_empty() {
            return collapsed;
        }
        if let Ok(canon) = std::fs::canonicalize(cursor) {
            let mut out = canon;
            for part in missing.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(parent) = cursor.parent() else {
            return collapsed;
        };
        if parent == cursor {
            return collapsed;
        }
        if let Some(name) = cursor.file_name() {
            missing.push(name.to_os_string());
        }
        cursor = parent;
    }
}

/// Lexical `.` and `..`, without asking the filesystem. An absolute path
/// cannot climb above its root.
fn collapse_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A file or folder's name for messages.
fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// External targets passed to `xdg-open` must never start with `-`, which
/// could be parsed as an option flag.
fn is_safe_external_target(target: &std::ffi::OsStr) -> bool {
    !target.as_encoded_bytes().starts_with(b"-")
}

/// A small dialog asking for a name. Returns (submit, cancel); Enter
/// submits and Escape cancels.
/// The fixed text of a name prompt.
struct PromptText<'a> {
    id: &'a str,
    heading: &'a str,
    /// The folder or path it applies to.
    detail: &'a str,
    /// The confirming button.
    action: &'a str,
}

fn name_modal(
    ctx: &egui::Context,
    text: PromptText<'_>,
    name: &mut String,
    error: Option<&str>,
    select: Option<usize>,
) -> (bool, bool) {
    let PromptText {
        id,
        heading,
        detail,
        action,
    } = text;
    let (mut submit, mut cancel) = ctx.input_mut(|i| {
        (
            i.consume_key(Modifiers::NONE, Key::Enter),
            i.consume_key(Modifiers::NONE, Key::Escape),
        )
    });
    let field = egui::Id::unique((id, "name"));
    egui::Modal::new(egui::Id::unique(id)).show(ctx, |ui| {
        ui.set_min_width(420.0);
        ui.heading(heading);
        ui.label(detail);
        if !ui.memory(|m| m.has_focus(field)) {
            ui.memory_mut(|m| m.request_focus(field));
        }
        let mut edit = egui::TextEdit::singleline(name)
            .id(field)
            .desired_width(f32::INFINITY)
            .show(ui);
        if let Some(n) = select {
            use egui::text::{CCursor, CCursorRange};
            edit.state
                .cursor
                .set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(n))));
            edit.state.store(ui.ctx(), field);
        }
        if let Some(error) = error {
            ui.label(RichText::new(error).color(theme::current(ui.ctx()).error));
        }
        ui.horizontal(|ui| {
            if ui.button(action).clicked() {
                submit = true;
            }
            if ui.button("Cancel").clicked() {
                cancel = true;
            }
        });
    });
    (submit, cancel)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// An app with its recent-files list kept in `dir`, never the real one.
    fn app(dir: &std::path::Path, path: Option<PathBuf>) -> App {
        let ctx = egui::Context::default();
        let recent = recent::Recent::from_store(Some(dir.join("recent")));
        App::with_recent(&ctx, path, recent)
    }

    fn text(app: &App) -> String {
        tab_text(app, app.active)
    }

    fn tab_text(app: &App, index: usize) -> String {
        let doc = &app.tabs[index].doc;
        doc.slice(0..doc.len()).into_owned()
    }

    fn type_into(app: &mut App, s: &str) {
        let doc = &mut app.tab_mut().doc;
        let end = doc.len();
        doc.apply(
            vec![inkmark_buffer::Edit::insert(end, s)],
            inkmark_buffer::Selection::caret(end),
            inkmark_buffer::Selection::caret(end + s.len()),
            inkmark_buffer::EditKind::Other,
        )
        .unwrap();
    }

    /// Advance width and atlas size of one proportional glyph.
    fn glyph_box(ctx: &egui::Context, c: char) -> (f32, f32, f32) {
        let font = egui::FontId::proportional(13.0);
        ctx.fonts_mut(|fonts| {
            let galley = fonts.layout_no_wrap(c.to_string(), font, egui::Color32::WHITE);
            let glyph = galley.rows[0].glyphs[0];
            (
                glyph.advance_width,
                glyph.uv_rect.size.x,
                glyph.uv_rect.size.y,
            )
        })
    }

    #[test]
    fn the_chrome_draws_the_folder_and_unsaved_marks() {
        let ctx = egui::Context::default();
        // Default proportional faces replace all three marks with one box.
        let mut first = ctx.run_ui(egui::RawInput::default(), |_| {});
        first.textures_delta.clear();
        let missing = glyph_box(&ctx, '▸');
        assert_eq!(glyph_box(&ctx, '▾').1, missing.1);
        assert_eq!(glyph_box(&ctx, '▾').2, missing.2);
        assert_eq!(glyph_box(&ctx, '●').1, missing.1);
        assert_eq!(glyph_box(&ctx, '●').2, missing.2);

        install_ui_font(&ctx);
        let mut second = ctx.run_ui(egui::RawInput::default(), |_| {});
        second.textures_delta.clear();
        for mark in ['▸', '▾', '●', '«', '»', '↑', '↗', '↻', '⊞', '∗'] {
            let drawn = glyph_box(&ctx, mark);
            assert_ne!(
                (drawn.1, drawn.2),
                (missing.1, missing.2),
                "{mark} still uses the missing-glyph box"
            );
        }
    }

    #[test]
    fn the_window_holds_one_tab() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path(), None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active, 0);
        assert!(!app.tab().preview);
        assert!(!app.find_open);
    }

    #[test]
    fn a_failed_open_is_not_remembered() {
        // Regression for #3.
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.md");
        fs::write(&bad, b"\xff\xfe not utf-8").unwrap();
        let mut app = app(dir.path(), None);
        app.open(bad.clone());
        assert!(app.error.is_some());
        assert!(app.recent.entries().is_empty());
        // A new file at a missing path is deliberate, so it is remembered.
        app.open(dir.path().join("new.md"));
        assert_eq!(app.recent.entries().len(), 1);
    }

    #[test]
    fn reloading_a_deleted_file_keeps_the_buffer() {
        // Regression for #5.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# notes\n").unwrap();
        let mut app = app(dir.path(), Some(path.clone()));
        type_into(&mut app, "unsaved\n");
        fs::remove_file(&path).unwrap();
        app.reload();
        assert_eq!(text(&app), "# notes\nunsaved\n");
        assert!(app.tab().doc.is_dirty());
        assert!(matches!(app.tab().banner, Some(Banner::DiskMissing)));
    }

    #[test]
    fn save_as_the_open_file_respects_changes_on_disk() {
        // Regression for #6.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one\n").unwrap();
        let mut app = app(dir.path(), Some(path.clone()));
        type_into(&mut app, "mine\n");
        fs::write(&path, "someone else's longer text\n").unwrap();
        app.save_as(path.clone());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "someone else's longer text\n"
        );
        assert!(matches!(app.tab().banner, Some(Banner::DiskChanged)));
        // Saving somewhere else is fine.
        app.save_as(dir.path().join("copy.md"));
        app.flush_saves();
        assert_eq!(
            fs::read_to_string(dir.path().join("copy.md")).unwrap(),
            "one\nmine\n"
        );
    }

    #[test]
    fn a_file_chosen_in_the_open_dialog_keeps_the_unsaved_tab() {
        // Regression for #7: the dialog used to drop the draft. The draft
        // stays, and the chosen file opens beside it.
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.md");
        fs::write(&other, "other\n").unwrap();
        let mut app = app(dir.path(), None);
        let (tx, rx) = mpsc::channel();
        app.dialog = Some(rx);
        // Typing while the dialog is open.
        type_into(&mut app, "draft");
        tx.send(DialogResult::Open(Some(other.clone()))).unwrap();
        app.poll_dialog(&egui::Context::default());
        assert!(app.confirm.is_none());
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(tab_text(&app, 0), "draft");
        assert_eq!(app.tab().doc.path(), Some(other.as_path()));
        assert_eq!(text(&app), "other\n");
    }

    #[test]
    fn command_line_picks_the_browser_root() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("notes");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("a.md");
        fs::write(&file, "# a\n").unwrap();
        let missing = folder.join("new.md");

        let opened = app(dir.path(), Some(file.clone()));
        assert_eq!(opened.browser.root(), folder);
        assert_eq!(opened.tab().doc.path(), Some(file.as_path()));

        let browsed = app(dir.path(), Some(folder.clone()));
        assert_eq!(browsed.browser.root(), folder);
        assert!(browsed.tab().doc.path().is_none());
        assert!(browsed.recent_list.is_none());
        // Browsing a folder does not remember the folder as a file. The
        // shared test store may still hold the file opened above.
        assert!(browsed.recent.entries().iter().all(|p| p != &folder));

        let created = app(dir.path(), Some(missing.clone()));
        assert_eq!(created.browser.root(), folder);
        assert_eq!(created.tab().doc.path(), Some(missing.as_path()));
        assert_eq!(text(&created), "");

        let cwd = std::env::current_dir().unwrap();
        let ctx = egui::Context::default();
        // A state directory of its own: the opens above wrote a session
        // next to `recent`, and a no-argument launch would restore it.
        let fresh = dir.path().join("fresh-state");
        fs::create_dir(&fresh).unwrap();
        let here = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(fresh.join("recent"))),
        );
        assert_eq!(here.browser.root(), cwd);
        assert!(here.tab().doc.path().is_none());
        assert!(here.recent_list.is_none());

        // Recent files are still offered when nothing was passed, and not
        // when a folder was.
        let remembered = dir.path().join("old.md");
        fs::write(&remembered, "old\n").unwrap();
        let state = dir.path().join("recent-state");
        fs::create_dir(&state).unwrap();
        let store = state.join("recent");
        let mut recent = recent::Recent::from_store(Some(store.clone()));
        recent.add(&remembered);
        let offered = App::with_recent(&ctx, None, recent);
        assert_eq!(offered.recent_list, Some(0));
        assert_eq!(offered.browser.root(), cwd);
        let again = recent::Recent::from_store(Some(store));
        let folder_hides_recent = App::with_recent(&ctx, Some(folder), again);
        assert!(folder_hides_recent.recent_list.is_none());
        assert_eq!(folder_hides_recent.browser.root(), dir.path().join("notes"));
    }

    #[test]
    fn leaving_live_only_mode_brings_the_code_pane_along() {
        // Regression for #2.
        let dir = tempfile::tempdir().unwrap();
        let text: String = (0..200).map(|i| format!("line {i}\n\n")).collect();
        let path = dir.path().join("long.md");
        fs::write(&path, &text).unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(path));
        app.mode = Mode::Live;
        app.tab_mut().focus = Pane::Live;
        let pos = inkmark_view::ScrollPos {
            line: 120,
            frac: 0.0,
        };
        {
            let tab = app.tab_mut();
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(&tab.doc, parse.output(), pos);
            }
        }
        app.cycle_mode(&ctx);
        assert!(app.mode == Mode::Split);
        assert_eq!(app.tab().code.scroll_pos(), pos);
    }

    fn drive(ctx: &egui::Context, app: &mut App, time: &mut f64, events: Vec<egui::Event>) {
        *time += 1.0 / 60.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_max(
                egui::Pos2::ZERO,
                egui::pos2(1000.0, 700.0),
            )),
            time: Some(*time),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            app.handle_shortcuts(ui.ctx());
            app.poll_dialog(ui.ctx());
            app.hold_focus_for_dialogs(ui.ctx());
            app.editor(ui);
            app.new_file_ui(ui.ctx());
            app.rename_ui(ui.ctx());
            app.trash_ui(ui.ctx());
        });
        out.textures_delta.clear();
    }

    fn click_at(ctx: &egui::Context, app: &mut App, time: &mut f64, pos: egui::Pos2) {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        drive(
            ctx,
            app,
            time,
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        drive(ctx, app, time, vec![button(false)]);
    }

    fn shortcut(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn wait_rows(ctx: &egui::Context, app: &mut App, time: &mut f64) {
        let start = std::time::Instant::now();
        loop {
            drive(ctx, app, time, vec![]);
            if app.browser.row_count() > 0 {
                return;
            }
            if start.elapsed() > std::time::Duration::from_secs(2) {
                panic!("sidebar listing did not arrive");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn sidebar_visibility_and_width_persist() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(app.sidebar.visible);
        let mut time = 0.0;
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::E, shift)],
        );
        assert!(!app.sidebar.visible);
        assert!(app.mode == Mode::Split);
        let stored = fs::read_to_string(dir.path().join("sidebar")).unwrap();
        assert!(stored.starts_with("0\n"), "{stored}");

        let ctx = egui::Context::default();
        let hidden = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(!hidden.sidebar.visible);

        // Show it again and drag the splitter. The new width is reloaded.
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::E, shift)],
        );
        assert!(app.sidebar.visible);
        let stored = dir.path().join("sidebar");
        let before = fs::read_to_string(&stored).unwrap();
        let start = egui::pos2(242.0, 80.0);
        let end = egui::pos2(320.0, 80.0);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::PointerMoved(end)],
        );
        let during = fs::read_to_string(&stored).unwrap();
        assert_eq!(during, before, "the width was written during the drag");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::PointerButton {
                pos: end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            app.sidebar.width > 240.0,
            "width stayed {}",
            app.sidebar.width
        );
        let after = fs::read_to_string(&stored).unwrap();
        assert_ne!(after, before, "releasing the drag did not store the width");
        let ctx = egui::Context::default();
        let reloaded = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(reloaded.sidebar.visible);
        assert_eq!(reloaded.sidebar.width, app.sidebar.width);
    }

    #[test]
    fn reopening_restores_panes_and_minimaps() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("recent");
        let layout_path = dir.path().join("layout");
        let ctx = egui::Context::default();
        let mut app = App::with_recent(&ctx, None, recent::Recent::from_store(Some(store.clone())));
        let mut time = 0.0;
        drive(&ctx, &mut app, &mut time, vec![]);
        assert!(!layout_path.exists(), "a frame wrote the layout");
        assert!(app.mode == Mode::Split);
        assert!(app.tab().code.show_minimap && app.tab().live().unwrap().show_minimap);

        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::E, egui::Modifiers::COMMAND)],
        );
        assert!(app.mode == Mode::Code && app.tab().focus == Pane::Code);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::M, egui::Modifiers::COMMAND)],
        );
        assert!(!app.tab().code.show_minimap);
        assert!(app.tab().live().unwrap().show_minimap);
        let stored = fs::read_to_string(&layout_path).unwrap();
        assert!(stored.starts_with("code\n0\n1\n"), "{stored}");

        let ctx = egui::Context::default();
        let mut app = App::with_recent(&ctx, None, recent::Recent::from_store(Some(store.clone())));
        assert!(app.mode == Mode::Code && app.tab().focus == Pane::Code);
        assert!(!app.tab().code.show_minimap);
        assert!(app.tab().live().unwrap().show_minimap);

        // Ctrl+2 leaves code-only and shows the live pane.
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Num2, egui::Modifiers::COMMAND)],
        );
        assert!(app.mode == Mode::Live && app.tab().focus == Pane::Live);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::M, egui::Modifiers::COMMAND)],
        );
        assert!(!app.tab().code.show_minimap && !app.tab().live().unwrap().show_minimap);

        let ctx = egui::Context::default();
        let app = App::with_recent(&ctx, None, recent::Recent::from_store(Some(store)));
        assert!(app.mode == Mode::Live && app.tab().focus == Pane::Live);
        assert!(!app.tab().code.show_minimap && !app.tab().live().unwrap().show_minimap);
    }

    #[test]
    fn reopening_restores_the_split_and_the_outline() {
        let dir = tempfile::tempdir().unwrap();
        let layout_path = dir.path().join("layout");
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        let mut time = 0.0;
        // The divider has to be drawn once before a press can grab it.
        drive(&ctx, &mut app, &mut time, vec![]);
        let panes_left = app.sidebar.width + outline::GAP;
        let panes_right = 1000.0 - outline::PREFERRED_WIDTH - outline::GAP;
        let width = panes_right - panes_left;
        let mid = layout::split_mid(panes_left, width, app.layout.split_fraction(width));
        let start = egui::pos2(mid, 80.0);
        let end = egui::pos2(mid + 80.0, 80.0);
        let down = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::PointerMoved(start), down(start, true)],
        );
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::PointerMoved(end)],
        );
        assert!(
            app.layout.code_fraction > 0.5,
            "split stayed {}",
            app.layout.code_fraction
        );
        assert!(
            !layout_path.exists(),
            "the split was written during the drag"
        );
        drive(&ctx, &mut app, &mut time, vec![down(end, false)]);
        let fraction = app.layout.code_fraction;
        let after_split = fs::read_to_string(&layout_path).unwrap();
        assert!(after_split.starts_with("split\n1\n1\n"), "{after_split}");

        let outline_x = panes_right + outline::GAP / 2.0;
        let outline_start = egui::pos2(outline_x, 80.0);
        let outline_end = egui::pos2(outline_x + 40.0, 80.0);
        // Arrive at the handle before the press, so the jump from the split
        // is not part of this drag.
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::PointerMoved(outline_start)],
        );
        drive(&ctx, &mut app, &mut time, vec![down(outline_start, true)]);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::PointerMoved(outline_end)],
        );
        assert!(
            app.layout.outline_width < outline::PREFERRED_WIDTH,
            "outline grew to {}",
            app.layout.outline_width
        );
        let during = fs::read_to_string(&layout_path).unwrap();
        assert_eq!(
            during, after_split,
            "the outline was written during the drag"
        );
        drive(&ctx, &mut app, &mut time, vec![down(outline_end, false)]);
        let outline_width = app.layout.outline_width;
        assert!(outline_width > outline::MIN_WIDTH, "{outline_width}");
        let (_, drawn) =
            outline::column_widths(1000.0, Some(app.sidebar.width), Some(outline_width));
        assert_eq!(drawn, outline_width);

        let ctx = egui::Context::default();
        let reloaded = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert_eq!(reloaded.layout.code_fraction, fraction);
        assert_eq!(reloaded.layout.outline_width, outline_width);
        assert!(reloaded.mode == Mode::Split);
        assert!(reloaded.tab().code.show_minimap && reloaded.tab().live().unwrap().show_minimap);
    }

    #[test]
    fn open_folder_uses_the_dialog_channel_and_keeps_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let other = dir.path().join("other");
        fs::create_dir(&notes).unwrap();
        fs::create_dir(&other).unwrap();
        let file = notes.join("a.md");
        fs::write(&file, "keep\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(file.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        let (tx, rx) = mpsc::channel();
        app.dialog_hook = Some(tx);
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(
                egui::Key::O,
                egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
            )],
        );
        assert_eq!(rx.try_recv().unwrap(), DialogKind::Folder);
        assert!(app.dialog.is_none());

        let (tx, dialog_rx) = mpsc::channel();
        app.dialog = Some(dialog_rx);
        tx.send(DialogResult::Folder(Some(other.clone()))).unwrap();
        app.poll_dialog(&ctx);
        assert_eq!(app.browser.root(), other);
        assert_eq!(app.tab().doc.path(), Some(file.as_path()));
        assert_eq!(text(&app), "keep\n");
    }

    #[test]
    fn open_folder_while_hidden_shows_and_focuses_the_sidebar() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let other = dir.path().join("other");
        fs::create_dir(&notes).unwrap();
        fs::create_dir(&other).unwrap();
        let file = notes.join("a.md");
        fs::write(&file, "keep\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(file.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(
                egui::Key::E,
                egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
            )],
        );
        assert!(!app.sidebar.visible);

        let (tx, dialog_rx) = mpsc::channel();
        app.dialog = Some(dialog_rx);
        tx.send(DialogResult::Folder(Some(other.clone()))).unwrap();
        drive(&ctx, &mut app, &mut time, vec![]);
        assert!(app.sidebar.visible);
        assert_eq!(app.browser.root(), other);
        assert!(
            app.browser.has_focus(&ctx),
            "the sidebar did not take focus"
        );
        let stored = fs::read_to_string(dir.path().join("sidebar")).unwrap();
        assert!(stored.starts_with("1\n"), "{stored}");
        assert_eq!(app.tab().doc.path(), Some(file.as_path()));
        assert_eq!(text(&app), "keep\n");
    }

    #[test]
    fn opening_from_the_sidebar_keeps_unsaved_edits_and_focuses_an_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        fs::create_dir(&notes).unwrap();
        let a = notes.join("a.md");
        let b = notes.join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(a.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        type_into(&mut app, "unsaved");
        let mut time = 0.0;
        wait_rows(&ctx, &mut app, &mut time);
        let rect = app.browser.row_rect(&b).expect("b.md should be on screen");
        click_at(&ctx, &mut app, &mut time, rect.center());
        assert!(app.confirm.is_none());
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert_eq!(text(&app), "b\n");
        assert_eq!(tab_text(&app, 0), "a\nunsaved");

        // A second click on a.md focuses the tab that already has it.
        let again = app.browser.row_rect(&a).expect("a.md should be on screen");
        click_at(&ctx, &mut app, &mut time, again.center());
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
        assert_eq!(text(&app), "a\nunsaved");
    }

    fn type_text(ctx: &egui::Context, app: &mut App, time: &mut f64, text: &str) {
        drive(ctx, app, time, vec![egui::Event::Text(text.to_string())]);
    }

    #[test]
    fn new_file_appends_md_refuses_an_existing_name_and_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let chapter = notes.join("chapter");
        fs::create_dir_all(&chapter).unwrap();
        fs::write(notes.join("a.md"), "a\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(notes.join("a.md")),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        let mut time = 0.0;
        wait_rows(&ctx, &mut app, &mut time);
        let chapter_row = app
            .browser
            .row_rect(&chapter)
            .expect("chapter should be listed");
        click_at(&ctx, &mut app, &mut time, chapter_row.center());

        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::N, egui::Modifiers::COMMAND)],
        );
        let prompt = app.new_file.as_ref().expect("Ctrl+N opens the prompt");
        assert_eq!(prompt.dir, chapter);
        // A blank name is refused and writes nothing.
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(
            app.new_file
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("file name")
        );
        assert!(!chapter.join("inside.md").exists());

        type_text(&ctx, &mut app, &mut time, "inside");
        assert_eq!(app.new_file.as_ref().unwrap().name, "inside");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let created = chapter.join("inside.md");
        assert_eq!(fs::read_to_string(&created).unwrap(), "");
        assert_eq!(app.tab().doc.path(), Some(created.as_path()));
        assert_eq!(text(&app), "");
        assert!(app.new_file.is_none());

        // The header button targets the open file's folder and refuses a clash.
        drive(&ctx, &mut app, &mut time, vec![]);
        let button = app.browser.new_file_rect().expect("New file button");
        click_at(&ctx, &mut app, &mut time, button.center());
        assert_eq!(app.new_file.as_ref().unwrap().dir, chapter);
        type_text(&ctx, &mut app, &mut time, "inside");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(
            app.new_file
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("already exists")
        );
        assert_eq!(fs::read_to_string(&created).unwrap(), "");
        assert_eq!(app.tab().doc.path(), Some(created.as_path()));

        // A name that already has a Markdown extension is not given another.
        app.new_file.as_mut().unwrap().name = "also.md".into();
        app.new_file.as_mut().unwrap().error = None;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let also = chapter.join("also.md");
        assert!(also.is_file());
        assert!(!chapter.join("also.md.md").exists());
        assert_eq!(app.tab().doc.path(), Some(also.as_path()));

        // Unsaved edits stay in their tab. The new file opens beside them.
        type_into(&mut app, "dirty");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::N, egui::Modifiers::COMMAND)],
        );
        type_text(&ctx, &mut app, &mut time, "fresh");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let fresh = chapter.join("fresh.md");
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "");
        assert!(app.confirm.is_none());
        assert_eq!(app.tab().doc.path(), Some(fresh.as_path()));
        assert_eq!(text(&app), "");
        let kept = app
            .tabs
            .iter()
            .find(|tab| tab.doc.path() == Some(also.as_path()))
            .expect("the dirty tab stays open");
        assert_eq!(kept.doc.slice(0..kept.doc.len()).as_ref(), "dirty");

        // No selection: the new file lands in the root.
        let root_note = dir.path().join("root-note");
        fs::create_dir(&root_note).unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(root_note.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent-root"))),
        );
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::N, egui::Modifiers::COMMAND)],
        );
        assert_eq!(app.new_file.as_ref().unwrap().dir, root_note);
        type_text(&ctx, &mut app, &mut time, "plain");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let plain = root_note.join("plain.md");
        assert!(plain.is_file());
        assert_eq!(app.tab().doc.path(), Some(plain.as_path()));
        assert_eq!(text(&app), "");
    }

    #[test]
    fn a_sibling_change_updates_the_tree_and_the_open_file_keeps_its_banner() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        fs::create_dir(&notes).unwrap();
        let open = notes.join("open.md");
        fs::write(&open, "open\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(open.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        let mut time = 0.0;
        wait_rows(&ctx, &mut app, &mut time);
        fs::write(notes.join("other.md"), "o\n").unwrap();
        let start = std::time::Instant::now();
        loop {
            drive(&ctx, &mut app, &mut time, vec![]);
            if app
                .browser
                .row_names()
                .iter()
                .any(|name| name == "other.md")
            {
                break;
            }
            if start.elapsed() > std::time::Duration::from_secs(1) {
                panic!(
                    "sibling did not appear within 1s: {:?}",
                    app.browser.row_names()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(text(&app), "open\n");
        assert!(app.tab().banner.is_none());

        type_into(&mut app, "mine\n");
        fs::write(&open, "changed by someone else\n").unwrap();
        app.next_disk_check = std::time::Instant::now();
        app.check_disk(&ctx);
        assert!(matches!(app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(text(&app), "open\nmine\n");
    }

    #[test]
    fn a_change_on_disk_is_announced_while_an_error_shows() {
        // From the first review: an error banner used to hide disk changes
        // until it was dismissed.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(path.clone()));
        type_into(&mut app, "mine\n");
        app.error = Some("Couldn't save: disk full".into());
        fs::write(&path, "changed elsewhere\n").unwrap();
        app.next_disk_check = Instant::now();
        app.check_disk(&ctx);
        assert!(matches!(app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(app.error.as_deref(), Some("Couldn't save: disk full"));
    }

    /// A trash that moves things into a folder of the test's own.
    struct FolderTrash(PathBuf);

    impl Trash for FolderTrash {
        fn trash(&self, path: &Path) -> std::io::Result<()> {
            fs::rename(path, self.0.join(path.file_name().unwrap()))
        }
    }

    #[test]
    fn renaming_the_open_file_keeps_its_unsaved_edits() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("draft.md");
        fs::write(&old, "one\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(old.clone()));
        type_into(&mut app, "unsaved\n");
        app.begin_rename(old.clone());
        assert_eq!(app.rename.as_ref().unwrap().name, "draft.md");
        let mut time = 0.0;
        // The stem is selected: typing replaces it and keeps `.md`.
        drive(&ctx, &mut app, &mut time, vec![]);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::Text("final".into())],
        );
        assert_eq!(app.rename.as_ref().unwrap().name, "final.md");
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let new = dir.path().join("final.md");
        assert!(app.rename.is_none());
        assert_eq!(app.tab().doc.path(), Some(new.as_path()));
        assert_eq!(text(&app), "one\nunsaved\n");
        assert!(app.tab().doc.is_dirty());
        // The rename itself isn't a change on disk.
        app.next_disk_check = Instant::now();
        app.check_disk(&ctx);
        assert!(app.tab().banner.is_none());
        assert_eq!(app.recent.entries()[0], new.canonicalize().unwrap());
        // Saving writes to the new name.
        app.save();
        app.flush_saves();
        assert_eq!(fs::read_to_string(&new).unwrap(), "one\nunsaved\n");
        assert!(!old.exists());
    }

    #[test]
    fn renaming_to_a_taken_name_says_so_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(dir.path().join("b.md"), "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        app.begin_rename(a.clone());
        app.rename.as_mut().unwrap().name = "b.md".into();
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let prompt = app.rename.as_ref().expect("still asking");
        assert!(
            prompt.error.as_deref().unwrap().contains("b.md"),
            "{:?}",
            prompt.error
        );
        assert_eq!(fs::read_to_string(dir.path().join("b.md")).unwrap(), "b\n");
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
    }

    #[test]
    fn moving_the_folder_of_the_open_file_takes_the_document_along() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let archive = dir.path().join("archive");
        fs::create_dir(&notes).unwrap();
        fs::create_dir(&archive).unwrap();
        let file = notes.join("a.md");
        fs::write(&file, "a\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(file.clone()));
        let (hook, kinds) = mpsc::channel();
        app.dialog_hook = Some(hook);
        app.apply_browser(&BrowserOutput {
            move_to: Some(notes.clone()),
            ..Default::default()
        });
        assert_eq!(kinds.try_recv().unwrap(), DialogKind::MoveTo(notes.clone()));
        app.dialog_hook = None;
        let (tx, rx) = mpsc::channel();
        app.dialog = Some(rx);
        tx.send(DialogResult::MoveTo(notes.clone(), Some(archive.clone())))
            .unwrap();
        app.poll_dialog(&ctx);
        let moved = archive.join("notes/a.md");
        assert!(moved.exists());
        assert_eq!(app.tab().doc.path(), Some(moved.as_path()));
        app.next_disk_check = Instant::now();
        app.check_disk(&ctx);
        assert!(app.tab().banner.is_none());

        // Dropping a row works the same way, and a refusal is an error.
        fs::write(dir.path().join("a.md"), "other\n").unwrap();
        app.apply_browser(&BrowserOutput {
            dropped: Some((moved.clone(), dir.path().to_path_buf())),
            ..Default::default()
        });
        assert!(
            app.error.as_deref().unwrap().contains("already exists"),
            "{:?}",
            app.error
        );
        assert_eq!(app.tab().doc.path(), Some(moved.as_path()));
    }

    #[test]
    fn trashing_asks_first_and_keeps_the_open_text() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        fs::write(&file, "a\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(file.clone()));
        app.trash = Box::new(FolderTrash(bin.path().to_path_buf()));
        app.apply_browser(&BrowserOutput {
            trash: Some(file.clone()),
            ..Default::default()
        });
        assert_eq!(app.trash_confirm, Some(file.clone()));
        let mut time = 0.0;
        // Escape cancels.
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(app.trash_confirm.is_none());
        assert!(file.exists());
        // Enter confirms.
        app.trash_confirm = Some(file.clone());
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(!file.exists());
        assert!(bin.path().join("a.md").exists());
        assert_eq!(text(&app), "a\n");
        assert!(matches!(app.tab().banner, Some(Banner::DiskMissing)));
    }

    #[test]
    fn renaming_a_background_tab_keeps_its_edits_on_the_new_path() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("a.md");
        let other = dir.path().join("b.md");
        fs::write(&old, "a\n").unwrap();
        fs::write(&other, "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(old.clone()));
        type_into(&mut app, "unsaved\n");
        app.request_open(other.clone());
        assert_eq!(app.tab().doc.path(), Some(other.as_path()));
        app.begin_rename(old.clone());
        app.rename.as_mut().unwrap().name = "renamed.md".into();
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let new = dir.path().join("renamed.md");
        assert!(app.rename.is_none());
        assert_eq!(app.tabs[0].doc.path(), Some(new.as_path()));
        assert_eq!(tab_text(&app, 0), "a\nunsaved\n");
        assert!(app.tabs[0].doc.is_dirty());
        assert_eq!(app.tab().doc.path(), Some(other.as_path()));
        app.activate(0);
        app.next_disk_check = Instant::now();
        app.check_disk(&ctx);
        assert!(
            app.tab().banner.is_none(),
            "the rename is not a disk change"
        );
        app.save();
        app.flush_saves();
        assert_eq!(fs::read_to_string(&new).unwrap(), "a\nunsaved\n");
        assert!(!old.exists(), "saving must not recreate the old path");
    }

    #[test]
    fn moving_a_background_files_folder_follows_that_tab() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let archive = dir.path().join("archive");
        fs::create_dir(&notes).unwrap();
        fs::create_dir(&archive).unwrap();
        let file = notes.join("a.md");
        let other = dir.path().join("b.md");
        fs::write(&file, "a\n").unwrap();
        fs::write(&other, "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(file.clone()));
        type_into(&mut app, "unsaved\n");
        app.request_open(other.clone());
        let (tx, rx) = mpsc::channel();
        app.dialog = Some(rx);
        tx.send(DialogResult::MoveTo(notes.clone(), Some(archive.clone())))
            .unwrap();
        app.poll_dialog(&ctx);
        let moved = archive.join("notes/a.md");
        assert!(moved.exists());
        assert!(!file.exists());
        assert_eq!(app.tabs[0].doc.path(), Some(moved.as_path()));
        assert_eq!(tab_text(&app, 0), "a\nunsaved\n");
        assert!(app.tabs[0].doc.is_dirty());
        assert_eq!(app.tab().doc.path(), Some(other.as_path()));
        app.activate(0);
        app.save();
        app.flush_saves();
        assert_eq!(fs::read_to_string(&moved).unwrap(), "a\nunsaved\n");
        assert!(!file.exists());
    }

    #[test]
    fn trashing_a_background_file_marks_that_tab_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        let other = dir.path().join("b.md");
        fs::write(&file, "a\n").unwrap();
        fs::write(&other, "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(file.clone()));
        type_into(&mut app, "unsaved\n");
        app.request_open(other.clone());
        app.trash = Box::new(FolderTrash(bin.path().to_path_buf()));
        app.trash_confirm = Some(file.clone());
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(!file.exists());
        assert!(bin.path().join("a.md").exists());
        assert_eq!(tab_text(&app, 0), "a\nunsaved\n");
        assert!(matches!(app.tabs[0].banner, Some(Banner::DiskMissing)));
        assert!(app.tabs[1].banner.is_none());
        assert_eq!(app.tab().doc.path(), Some(other.as_path()));
        assert_eq!(text(&app), "b\n");
    }

    /// Frames until the parse is in and any jump from a followed link is done.
    fn settle(ctx: &egui::Context, app: &mut App, time: &mut f64) {
        let start = Instant::now();
        while !app.tab().parse().unwrap().is_settled() || app.pending_jump.is_some() {
            drive(ctx, app, time, vec![]);
            assert!(start.elapsed() < Duration::from_secs(5), "never settled");
            std::thread::sleep(Duration::from_millis(2));
        }
        drive(ctx, app, time, vec![]);
    }

    fn offset_of(app: &App, needle: &str) -> usize {
        text(app).find(needle).unwrap()
    }

    #[test]
    fn following_a_link_to_another_note_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "Intro.\n\nSee [the second part](b.md#second-part).\n").unwrap();
        fs::write(&b, "# First\n\ntext\n\n## Second part\n\nend\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        let clicked_from = offset_of(&app, "Intro") + 2;
        app.jump_to(clicked_from);
        drive(&ctx, &mut app, &mut time, vec![]);
        app.follow(offset_of(&app, "second part"));
        settle(&ctx, &mut app, &mut time);
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert_eq!(app.selection().head, offset_of(&app, "Second part"));
        // Alt+Left: back to a.md, where the caret was.
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::ArrowLeft, egui::Modifiers::ALT)],
        );
        settle(&ctx, &mut app, &mut time);
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
        assert_eq!(app.selection().head, clicked_from);
        assert!(app.back.is_empty());
    }

    #[test]
    fn following_a_link_keeps_unsaved_edits() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "[next](b.md)\n").unwrap();
        fs::write(&b, "# B\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        type_into(&mut app, "draft");
        drive(&ctx, &mut app, &mut time, vec![]);
        app.follow(1);
        assert!(app.confirm.is_none());
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert!(app.tab().preview);
        assert!(tab_text(&app, 0).ends_with("draft"));
    }

    #[test]
    fn a_middle_click_on_a_link_opens_a_pinned_tab() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "[next](b.md)\n").unwrap();
        fs::write(&b, "# B\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.sidebar.visible = false;
        run.frame(vec![egui::Event::ModifiersChanged(
            egui::Modifiers::COMMAND,
        )]);
        let mut found = None;
        for x in (20..240).step_by(4) {
            for y in [16.0_f32, 24.0, 32.0] {
                let pos = egui::pos2(x as f32, y);
                run.frame(vec![egui::Event::PointerMoved(pos)]);
                if run.out.platform_output.cursor_icon == egui::CursorIcon::PointingHand {
                    found = Some(pos);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let pos = found.expect("the link shows a hand under Ctrl");
        run.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
        run.click_pos(pos, egui::PointerButton::Middle);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        assert_eq!(run.app.tabs[0].doc.path(), Some(a.as_path()));
        assert_eq!(tab_text(&run.app, 0), "[next](b.md)\n");
    }

    #[test]
    fn a_middle_click_on_a_same_file_link_pins_the_preview() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "[see](#part)\n\n## Part\n\nend\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.sidebar.visible = true;
        let at = run.row_center(&b);
        run.click_pos(at, egui::PointerButton::Primary);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert!(run.app.tab().preview);
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        let pos = run.link_hand();
        run.click_pos(pos, egui::PointerButton::Middle);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        assert_eq!(run.app.selection().head, offset_of(&run.app, "Part"));
        assert!(
            run.app
                .tabs
                .iter()
                .filter(|tab| tab.doc.path() == Some(b.as_path()))
                .count()
                == 1
        );
    }

    #[test]
    fn a_middle_click_on_a_footnote_pins_the_preview() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "See [^1].\n\n[^1]: the note\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let at = run.row_center(&b);
        run.click_pos(at, egui::PointerButton::Primary);
        run.settle();
        assert!(run.app.tab().preview);
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        let pos = run.link_hand();
        run.click_pos(pos, egui::PointerButton::Middle);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        assert_eq!(run.app.selection().head, offset_of(&run.app, "the note"));
    }

    #[test]
    fn a_middle_click_on_another_file_leaves_the_source_preview() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "[next](b.md)\n").unwrap();
        fs::write(&b, "# B\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        let mut run = Run::new(dir.path(), Some(c));
        run.app.sidebar.visible = true;
        let at = run.row_center(&a);
        run.click_pos(at, egui::PointerButton::Primary);
        run.settle();
        assert!(run.app.tab().preview);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        let pos = run.link_hand();
        run.click_pos(pos, egui::PointerButton::Middle);
        run.settle();
        assert_eq!(run.app.tabs.len(), 3);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        assert!(
            run.app
                .tabs
                .iter()
                .any(|tab| tab.doc.path() == Some(a.as_path()) && tab.preview)
        );
    }

    #[test]
    fn a_followed_link_keeps_its_jump_after_switching_away() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "Intro.\n\nSee [the second part](b.md#second-part).\n").unwrap();
        fs::write(&b, "# First\n\ntext\n\n## Second part\n\nend\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        let from = offset_of(&run.app, "Intro") + 2;
        run.app.jump_to(from);
        run.app.follow(offset_of(&run.app, "second part"));
        assert!(run.app.pending_jump.is_some());
        assert!(run.app.pending_history.is_some());
        run.app.activate(0);
        let kept = run.app.tab().code.selection();
        run.settle();
        assert!(run.app.pending_history.is_none());
        assert!(!run.app.back.is_empty());
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        assert_eq!(run.app.tab().code.selection(), kept);
        let opened = run
            .app
            .tabs
            .iter()
            .find(|tab| tab.doc.path() == Some(b.as_path()))
            .expect("b stayed open");
        let head = opened.code.selection().head;
        let end = opened.doc.len().min(head + "Second part".len());
        assert_eq!(opened.doc.slice(head..end).as_ref(), "Second part");
    }

    #[test]
    fn web_links_open_outside_and_other_targets_explain_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(
            &a,
            "[site](https://example.org/x) [pic](photo.png) [js](javascript:x) [gone](#nowhere)\n",
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.follow(offset_of(&app, "site"));
        assert_eq!(app.opened_urls, vec!["https://example.org/x".to_owned()]);
        for (needle, says) in [
            ("pic", "photo.png"),
            ("js]", "javascript"),
            ("gone", "#nowhere"),
        ] {
            app.hint = None;
            app.follow(offset_of(&app, needle));
            let hint = app
                .hint
                .as_ref()
                .map(|(h, _)| h.clone())
                .unwrap_or_default();
            assert!(hint.contains(says), "{needle}: {hint:?}");
        }
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
        assert!(
            app.back.is_empty(),
            "nothing followed, nothing to go back to"
        );
    }

    #[test]
    fn a_footnote_reference_jumps_to_its_note_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "Claim[^1] here.\n\nMore.\n\n[^1]: The source.\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.jump_to(2);
        app.follow(offset_of(&app, "[^1]"));
        assert_eq!(app.selection().head, offset_of(&app, "The source"));
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::ArrowLeft, egui::Modifiers::ALT)],
        );
        assert_eq!(app.selection().head, 2);
    }

    #[test]
    fn confirming_a_rename_unchanged_keeps_a_dotted_name() {
        // Review of #24: `my.notes.md` used to lose its `.md`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("2024.01.02.md");
        fs::write(&path, "x\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(path.clone()));
        let mut time = 0.0;
        app.begin_rename(path.clone());
        drive(&ctx, &mut app, &mut time, vec![]);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(app.rename.is_none());
        assert!(path.exists());
        assert_eq!(app.tab().doc.path(), Some(path.as_path()));
        // Editing the selected stem keeps the extension too.
        app.begin_rename(path.clone());
        drive(&ctx, &mut app, &mut time, vec![]);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::Text("2024.01.03".into())],
        );
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let renamed = dir.path().join("2024.01.03.md");
        assert!(renamed.exists());
        assert_eq!(app.tab().doc.path(), Some(renamed.as_path()));
    }

    #[test]
    fn back_follows_a_rename_and_never_opens_a_missing_file() {
        // Review of #24: Back to the old name used to open an empty new
        // file there, dropping the note.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "Claim[^1].\n\n[^1]: Source.\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.jump_to(2);
        app.follow(offset_of(&app, "[^1]"));
        let b = dir.path().join("b.md");
        app.begin_rename(a.clone());
        app.rename.as_mut().unwrap().name = "b.md".into();
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::ArrowLeft, egui::Modifiers::ALT)],
        );
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert_eq!(app.selection().head, 2);
        assert_eq!(text(&app), "Claim[^1].\n\n[^1]: Source.\n");

        // A place in a file deleted since: say so, stay put.
        let gone = dir.path().join("gone.md");
        app.back.push(Place {
            path: Some(gone.clone()),
            offset: 0,
        });
        app.go_back();
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert!(app.hint.as_ref().unwrap().0.contains("gone.md"));
        assert!(!gone.exists());
    }

    #[test]
    fn a_link_to_a_missing_note_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "[todo](later.md)\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.follow(1);
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
        assert!(app.hint.as_ref().unwrap().0.contains("later.md"));
        assert!(app.back.is_empty());
    }

    #[test]
    fn ctrl_click_in_the_live_pane_jumps_while_the_code_pane_has_focus() {
        // Review of #24: the jump ran before the click's release moved
        // focus, and mirroring the clicked pane's old caret undid it.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "Claim[^1] here.\n\nMore.\n\n[^1]: The source.\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a));
        app.sidebar.visible = false;
        assert!(app.mode == Mode::Split && app.tab().focus == Pane::Code);
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::ModifiersChanged(egui::Modifiers::COMMAND)],
        );
        // Find the reference in the live pane (right half of the panes, with
        // the outline beyond it) by the hand cursor Ctrl shows over links.
        let frame_cursor = |app: &mut App, time: &mut f64, pos: egui::Pos2| {
            *time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_max(
                    egui::Pos2::ZERO,
                    egui::pos2(1000.0, 700.0),
                )),
                time: Some(*time),
                events: vec![egui::Event::PointerMoved(pos)],
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| app.editor(ui));
            out.platform_output.cursor_icon
        };
        let y = 30.0;
        let (_, outline_w) = outline::column_widths(1000.0, None, Some(outline::PREFERRED_WIDTH));
        let panes_right = 1000.0 - outline_w - outline::GAP;
        let live_left = (panes_right / 2.0) as i32 + 16;
        let live_right = panes_right as i32 - 8;
        let mut found = None;
        for x in (live_left..live_right).step_by(3) {
            for y in [y - 20.0, y - 10.0, y, y + 10.0] {
                let pos = egui::pos2(x as f32, y);
                if frame_cursor(&mut app, &mut time, pos) == egui::CursorIcon::PointingHand {
                    found = Some(pos);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let pos = found.expect("the reference shows a hand under Ctrl");
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::COMMAND,
        };
        drive(&ctx, &mut app, &mut time, vec![button(true)]);
        drive(&ctx, &mut app, &mut time, vec![button(false)]);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)],
        );
        let note = offset_of(&app, "The source");
        assert_eq!(app.tab().live().unwrap().selection().head, note);
        assert_eq!(app.tab().code.selection().head, note);
    }

    /// Runs whole-app frames (`App::frame`, as the window does) and keeps
    /// what each frame drew and asked the window to do.
    struct Run {
        ctx: egui::Context,
        app: App,
        time: f64,
        out: egui::FullOutput,
    }

    impl Run {
        fn new(dir: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Self {
            let ctx = egui::Context::default();
            let recent = recent::Recent::from_store(Some(dir.join("recent")));
            let app = App::with_recent(&ctx, paths, recent);
            let mut run = Self {
                ctx,
                app,
                time: 0.0,
                out: Default::default(),
            };
            run.settle();
            run
        }

        fn input(&mut self, events: Vec<egui::Event>) -> egui::RawInput {
            self.time += 1.0 / 60.0;
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_max(
                    egui::Pos2::ZERO,
                    egui::pos2(1000.0, 700.0),
                )),
                time: Some(self.time),
                events,
                ..Default::default()
            }
        }

        fn run(&mut self, input: egui::RawInput) {
            let app = &mut self.app;
            self.out = self.ctx.run_ui(input, |ui| app.frame(ui));
            self.out.textures_delta.clear();
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = self.input(events);
            self.run(input);
        }

        fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
            self.frame(vec![shortcut(key, modifiers)]);
        }

        /// The window's close button.
        fn close_window(&mut self) {
            let mut input = self.input(vec![]);
            input.viewports.insert(
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    events: vec![egui::ViewportEvent::Close],
                    ..Default::default()
                },
            );
            self.run(input);
        }

        fn sent(&self, command: &ViewportCommand) -> bool {
            self.out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|v| v.commands.contains(command))
        }

        /// Where the last frame drew `text` (a button or a list row).
        fn text_rect(&self, text: &str) -> Option<egui::Rect> {
            fn find(shape: &egui::Shape, text: &str) -> Option<egui::Rect> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == text => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()))
                    }
                    egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| find(s, text)),
                    _ => None,
                }
            }
            // The last match is drawn on top (a dialog over the sidebar).
            self.out
                .shapes
                .iter()
                .rev()
                .find_map(|c| find(&c.shape, text))
        }

        fn click_text(&mut self, text: &str) {
            self.click_text_button(text, egui::PointerButton::Primary);
        }

        /// Clicks a tab chip. Marks share the title's galley, so the title
        /// alone is not on screen once a chip is dirty, changed, or missing.
        fn click_tab(&mut self, title: &str) {
            let candidates = [
                title.to_owned(),
                format!("{title} ●"),
                format!("{title} ↻"),
                format!("{title} ✕"),
                format!("{title} ● ↻"),
                format!("{title} ● ✕"),
            ];
            for _ in 0..3 {
                if candidates.iter().any(|text| self.text_rect(text).is_some()) {
                    break;
                }
                self.frame(vec![]);
            }
            let shown = candidates
                .iter()
                .find(|text| self.text_rect(text).is_some())
                .unwrap_or_else(|| panic!("{title:?} isn't on screen"));
            self.click_text(shown);
        }

        fn click_text_button(&mut self, text: &str, button: egui::PointerButton) {
            // A dialog's first frame only measures it; give it a frame or
            // two to be drawn.
            for _ in 0..3 {
                if self.text_rect(text).is_some() {
                    break;
                }
                self.frame(vec![]);
            }
            let at = self
                .text_rect(text)
                .unwrap_or_else(|| panic!("{text:?} isn't on screen"))
                .center();
            let press = |pressed| egui::Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(at)]);
            self.frame(vec![press(true)]);
            self.frame(vec![press(false)]);
            self.frame(vec![]);
        }

        /// Where a link under the pointer shows a hand while Ctrl is held.
        fn link_hand(&mut self) -> egui::Pos2 {
            self.frame(vec![egui::Event::ModifiersChanged(
                egui::Modifiers::COMMAND,
            )]);
            let mut found = None;
            for x in (8..480).step_by(4) {
                for y in (12..96).step_by(4) {
                    let pos = egui::pos2(x as f32, y as f32);
                    self.frame(vec![egui::Event::PointerMoved(pos)]);
                    if self.out.platform_output.cursor_icon == egui::CursorIcon::PointingHand {
                        found = Some(pos);
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            self.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
            found.expect("the link shows a hand under Ctrl")
        }

        fn click_pos(&mut self, pos: egui::Pos2, button: egui::PointerButton) {
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(pos), press(true)]);
            self.frame(vec![press(false)]);
            self.frame(vec![]);
        }

        fn row_center(&mut self, path: &Path) -> egui::Pos2 {
            let start = Instant::now();
            loop {
                if let Some(row) = self.app.browser.row_rect(path) {
                    return row.center();
                }
                self.frame(vec![]);
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "sidebar listing did not arrive"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Every place the last frame drew `text`.
        fn text_rects(&self, text: &str) -> Vec<egui::Rect> {
            fn walk(shape: &egui::Shape, text: &str, out: &mut Vec<egui::Rect>) {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == text => {
                        out.push(t.galley.rect.translate(t.pos.to_vec2()));
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, text, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clip in &self.out.shapes {
                walk(&clip.shape, text, &mut out);
            }
            out
        }

        /// Clicks the topmost `mark` in the code pane. The sidebar draws the
        /// same ▾ and ▸ further left.
        fn click_code_mark(&mut self, mark: &str) {
            let in_code = |rect: &egui::Rect| rect.left() > 220.0 && rect.left() < 520.0;
            for _ in 0..3 {
                if self.text_rects(mark).iter().any(in_code) {
                    break;
                }
                self.frame(vec![]);
            }
            let at = self
                .text_rects(mark)
                .into_iter()
                .filter(in_code)
                .min_by(|a, b| a.top().total_cmp(&b.top()))
                .unwrap_or_else(|| panic!("{mark} isn't in the code pane"))
                .center();
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(at)]);
            self.frame(vec![button(true)]);
            self.frame(vec![button(false)]);
            self.frame(vec![]);
        }

        fn settle(&mut self) {
            let start = Instant::now();
            while self
                .app
                .tabs
                .get(self.app.active)
                .and_then(Tab::parse)
                .is_some_and(|parse| !parse.is_settled())
                || self.app.pending_jump.is_some()
            {
                self.frame(vec![]);
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(2));
            }
            self.frame(vec![]);
        }

        fn wait_search(&mut self) {
            let start = Instant::now();
            while !self.app.search.settled() {
                self.frame(vec![]);
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "folder search did not finish"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            self.frame(vec![]);
        }

        fn wait_find(&mut self) {
            let start = Instant::now();
            while self.app.tab().find.scanning() {
                self.frame(vec![]);
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "regex find did not finish"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            self.frame(vec![]);
        }

        fn wait_saves(&mut self) {
            let start = Instant::now();
            while self.app.saves.has_pending() {
                self.frame(vec![]);
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "save did not finish"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            self.frame(vec![]);
        }

        fn check_disk_now(&mut self) {
            self.app.next_disk_check = Instant::now();
            self.frame(vec![]);
        }

        fn frame_sized(&mut self, events: Vec<egui::Event>, size: egui::Vec2) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            self.run(input);
        }

        /// `text` was drawn inside the clip that contains it, so a row
        /// scrolled off the list does not count.
        fn text_in_view(&self, text: &str) -> bool {
            fn find(shape: &egui::Shape, text: &str) -> Option<egui::Rect> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == text => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()))
                    }
                    egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, text)),
                    _ => None,
                }
            }
            self.out.shapes.iter().any(|clip| {
                find(&clip.shape, text).is_some_and(|rect| clip.clip_rect.intersects(rect))
            })
        }
    }

    #[test]
    fn wheel_notch_and_minimap_drag_move_many_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let text: String = (0..400)
            .map(|i| format!("line {i} of the notes\n"))
            .collect();
        fs::write(&path, &text).unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.app.sidebar.visible = false;
        run.app.layout.outline_visible = false;
        run.frame(vec![]);
        let before = run.app.tab().code.scroll_pos().line;
        run.frame(vec![
            egui::Event::PointerMoved(egui::pos2(120.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -1.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        run.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 0.0),
            phase: egui::TouchPhase::End,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        }]);
        for _ in 0..8 {
            run.frame(vec![]);
        }
        let notch = run.app.tab().code.scroll_pos().line;
        let live = run
            .app
            .tab()
            .live()
            .unwrap()
            .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
            .line;
        let x = 1000.0 - 10.0 - inkmark_minimap::WIDTH / 2.0;
        // Right pane's minimap, at the screen edge. Left pane's is near the split.
        let mini_x = x;
        let press = |x, y, pressed| egui::Event::PointerButton {
            pos: egui::pos2(x, y),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run.app
            .tab_mut()
            .code
            .set_scroll_pos(inkmark_view::ScrollPos { line: 0, frac: 0.0 });
        run.frame(vec![
            egui::Event::PointerMoved(egui::pos2(mini_x, 30.0)),
            press(mini_x, 30.0, true),
        ]);
        let mut steps = Vec::new();
        for y in [50.0, 70.0, 90.0, 140.0] {
            run.frame(vec![egui::Event::PointerMoved(egui::pos2(mini_x, y))]);
            steps.push(run.app.tab().code.scroll_pos().line);
        }
        let dragged = *steps.last().unwrap_or(&0);
        run.frame(vec![press(mini_x, 140.0, false)]);
        run.app
            .tab_mut()
            .code
            .set_scroll_pos(inkmark_view::ScrollPos { line: 0, frac: 0.0 });
        let bar_x = 1000.0 - 5.0;
        run.frame(vec![
            egui::Event::PointerMoved(egui::pos2(bar_x, 40.0)),
            press(bar_x, 40.0, true),
        ]);
        run.frame(vec![egui::Event::PointerMoved(egui::pos2(bar_x, 280.0))]);
        let bar = run
            .app
            .tab()
            .live()
            .unwrap()
            .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
            .line;
        assert!(
            notch >= before + 4,
            "notch {notch} (live {live}), minimap steps {steps:?}, bar {bar}, probe x {x}"
        );
        assert!(
            dragged > 20,
            "minimap drag landed on {dragged} after notch {notch}"
        );
        assert!(bar > 20, "scrollbar drag landed on {bar}");
    }

    #[test]
    fn find_selects_a_match_and_replace_all_is_one_undo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one cat\ntwo cat\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.key(egui::Key::F, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("cat".into())]);
        run.frame(vec![]);
        assert_eq!(text(&run.app), "one cat\ntwo cat\n");
        assert_eq!(run.app.tab().code.selection().range(), 4..7);
        assert_eq!(run.app.tab().find.match_count(), 2);
        assert_eq!(run.app.tab().find.match_index(), Some(1));

        run.app.tab_mut().find.set_replacement("dog");
        run.click_text("Replace all");
        assert_eq!(text(&run.app), "one dog\ntwo dog\n");
        run.key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(text(&run.app), "one cat\ntwo cat\n");
        assert!(!run.app.tab().doc.can_undo());
    }

    #[test]
    fn content_md_scrolls_past_the_first_screen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let text: String = (0..80)
            .map(|i| format!("section {i}. {}\n\n", "word ".repeat(40)))
            .collect();
        fs::write(&path, &text).unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.app.sidebar.visible = false;
        run.app.layout.outline_visible = false;
        for _ in 0..5 {
            run.frame(vec![]);
        }
        let lines = run.app.tab().doc.line_count();
        let height = run.app.tab().live().unwrap().content_height();
        run.app
            .tab_mut()
            .code
            .set_scroll_pos(inkmark_view::ScrollPos {
                line: 80,
                frac: 0.0,
            });
        {
            let tab = run.app.tab_mut();
            let pos = inkmark_view::ScrollPos {
                line: 80,
                frac: 0.0,
            };
            let doc_lines = tab.doc.line_count();
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(&tab.doc, parse.output(), pos);
            }
            let _ = doc_lines;
        }
        for _ in 0..5 {
            run.frame(vec![]);
        }
        let code = run.app.tab().code.scroll_pos().line;
        let live = run
            .app
            .tab()
            .live()
            .unwrap()
            .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
            .line;
        let top = run.app.tab().live().unwrap().view_top();
        let height_after = run.app.tab().live().unwrap().content_height();
        assert!(
            code > 40 && live > 40,
            "lines {lines} height {height:.0} after {height_after:.0} code {code} live {live} top {top:?}"
        );
        run.app
            .tab_mut()
            .code
            .set_scroll_pos(inkmark_view::ScrollPos { line: 0, frac: 0.0 });
        {
            let tab = run.app.tab_mut();
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(
                    &tab.doc,
                    parse.output(),
                    inkmark_view::ScrollPos { line: 0, frac: 0.0 },
                );
            }
        }
        for _ in 0..3 {
            run.frame(vec![]);
        }
        // The code pane stays focused while the pointer is over the preview.
        // fcitx then echoes an empty preedit on every frame. Re-arming reveal
        // from that echo pulls the code pane back to line 0, and split sync
        // copies that onto the preview.
        run.app.tab_mut().code.request_focus(&run.ctx);
        run.frame(vec![]);
        assert!(
            run.app.tab().code.has_focus(&run.ctx),
            "the code pane is not focused, so the preedit echo would not run"
        );
        let echo = || {
            egui::Event::Ime(egui::ImeEvent::Preedit {
                text: String::new(),
                active_range_chars: None,
            })
        };
        // x=700 is the live pane on the 1000-wide split. A Wayland notch is a
        // line unit, then a later zero point move. Neither is TouchPhase::End.
        // The first source line is taller than one notch, so the code pane
        // can still report line 0 while sitting partway down that line.
        let at = egui::pos2(700.0, 200.0);
        for _ in 0..4 {
            run.frame(vec![
                egui::Event::PointerMoved(at),
                echo(),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, -1.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            let moved = run.app.tab().code.scroll_pos();
            run.frame(vec![
                egui::Event::PointerMoved(at),
                echo(),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 0.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            let held = run.app.tab().code.scroll_pos();
            assert!(
                held.line > moved.line
                    || (held.line == moved.line && held.frac + 1e-3 >= moved.frac),
                "point event snapped the code pane back to line 0 ({held:?} from {moved:?})"
            );
        }
        let live_line = run
            .app
            .tab()
            .live()
            .unwrap()
            .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
            .line;
        let code_line = run.app.tab().code.scroll_pos().line;
        assert!(
            code_line >= 4 && live_line >= 4,
            "notch ended early code {code_line} live {live_line}"
        );
    }

    #[test]
    fn find_query_stays_on_its_tab() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "aaaa aaaa cat\n").unwrap();
        fs::write(&b, "cat dog\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.key(egui::Key::F, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("cat".into())]);
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection().range(), 10..13);
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        run.app.open(b);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        // The new tab did not inherit the query or the old match ranges.
        run.key(egui::Key::F3, egui::Modifiers::NONE);
        assert_eq!(text(&run.app), "cat dog\n");
        assert_eq!(run.app.tab().code.selection().range(), 0..0);
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.key(egui::Key::F3, egui::Modifiers::NONE);
        assert_eq!(text(&run.app), "aaaa aaaa cat\n");
        assert_eq!(run.app.tab().code.selection().range(), 10..13);
    }

    #[test]
    fn a_filename_query_opens_that_note() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.md"), "hello\n").unwrap();
        fs::write(dir.path().join("beta.md"), "token\n").unwrap();
        let mut run = Run::new(dir.path(), Some(dir.path().to_path_buf()));
        run.app.sidebar.visible = false;
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        assert!(run.app.sidebar.visible);
        assert!(run.app.search.is_open());
        run.frame(vec![egui::Event::Text("alpha".into())]);
        run.wait_search();
        run.click_text("alpha.md");
        assert_eq!(
            run.app
                .tab()
                .doc
                .path()
                .and_then(|path| path.file_name().map(|n| n.to_owned())),
            Some(std::ffi::OsString::from("alpha.md"))
        );
        assert_eq!(text(&run.app), "hello\n");
        assert!(run.app.tab().preview);
    }

    #[test]
    fn a_content_query_opens_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha.md");
        fs::write(&alpha, "hello\n").unwrap();
        fs::write(dir.path().join("beta.md"), "see token here\n").unwrap();
        let mut run = Run::new(dir.path(), Some(alpha));
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("token".into())]);
        run.wait_search();
        run.click_text("beta.md  see token here");
        run.settle();
        assert_eq!(
            run.app
                .tab()
                .doc
                .path()
                .and_then(|path| path.file_name().map(|n| n.to_owned())),
            Some(std::ffi::OsString::from("beta.md"))
        );
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "token"
        );
        assert!(run.app.tab().preview);
    }

    #[test]
    fn a_single_click_reuses_the_preview_and_a_double_click_pins() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.sidebar.visible = true;
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(run.app.tab().preview);
        assert!(run.app.tab().code.has_focus(&run.ctx));
        assert_eq!(text(&run.app), "beta\n");
        assert_eq!(tab_text(&run.app, 0), "alpha\n");

        let at_c = run.row_center(&c);
        run.click_pos(at_c, egui::PointerButton::Primary);
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        assert!(run.app.tab().preview);
        assert!(
            run.app
                .tabs
                .iter()
                .all(|tab| tab.doc.path() != Some(b.as_path()))
        );

        // The second click of a double click pins, and the pinned file stays
        // when the next single click opens something else.
        run.click_pos(at_b, egui::PointerButton::Primary);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        assert!(run.app.confirm.is_none());
        run.click_pos(at_c, egui::PointerButton::Primary);
        assert_eq!(run.app.tabs.len(), 3);
        assert_eq!(run.app.tabs[1].doc.path(), Some(b.as_path()));
        assert!(!run.app.tabs[1].preview);
        assert!(run.app.tab().preview);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
    }

    #[test]
    fn editing_a_preview_pins_it() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert!(run.app.tab().preview);
        run.frame(vec![egui::Event::Text("Z".into())]);
        assert!(!run.app.tab().preview);
        assert_eq!(text(&run.app), "Zbeta\n");
        let at_c = run.row_center(&c);
        run.click_pos(at_c, egui::PointerButton::Primary);
        assert_eq!(run.app.tabs.len(), 3);
        assert_eq!(run.app.tabs[1].doc.path(), Some(b.as_path()));
        assert!(!run.app.tabs[1].preview);
        assert_eq!(tab_text(&run.app, 1), "Zbeta\n");
    }

    #[test]
    fn a_double_click_does_not_replace_a_dirty_tab() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        run.frame(vec![egui::Event::Text("Z".into())]);
        let at = run.row_center(&b);
        run.click_pos(at, egui::PointerButton::Primary);
        run.click_pos(at, egui::PointerButton::Primary);
        assert!(run.app.confirm.is_none());
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(tab_text(&run.app, 0), "Zalpha\n");
        assert!(!run.app.tabs[0].preview);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
    }

    #[test]
    fn a_missing_preview_is_kept_when_another_file_opens() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert!(run.app.tab().preview);
        fs::remove_file(&b).unwrap();
        run.check_disk_now();
        assert!(matches!(run.app.tab().disk, Some(Banner::DiskMissing)));
        // The listing drops b.md and puts its missing row at the end, on the
        // rectangle c.md just left. A click there is a second click on b.md.
        run.app.open_tab(c.clone(), false);
        assert!(run.app.confirm.is_none());
        assert_eq!(run.app.tabs.len(), 3);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        assert!(run.app.tab().preview);
        let kept = run
            .app
            .tabs
            .iter()
            .find(|tab| tab.doc.path() == Some(b.as_path()))
            .expect("the missing preview stayed open");
        assert!(!kept.preview);
        assert!(matches!(kept.disk, Some(Banner::DiskMissing)));
        assert_eq!(tab_text(&run.app, 1), "beta\n");
    }

    #[test]
    fn ctrl_tab_onto_a_preview_does_not_pin_it() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.sidebar.visible = true;
        run.frame(vec![egui::Event::Text("Z".into())]);
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert!(run.app.tab().preview);
        run.click_tab("a.md");
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(run.app.tab().preview);
    }

    #[test]
    fn closing_the_front_tab_does_not_pin_the_preview_it_lands_on() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.sidebar.visible = true;
        run.frame(vec![egui::Event::Text("Z".into())]);
        run.key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert!(!run.app.tab().doc.is_dirty());
        assert_ne!(run.app.tab().doc.epoch(), 0);
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert!(run.app.tab().preview);
        run.click_tab("a.md");
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert!(run.app.confirm.is_none());
        assert_eq!(run.app.tabs.len(), 1);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(run.app.tab().preview);
        assert_eq!(text(&run.app), "beta\n");
    }

    #[test]
    fn closing_a_background_tab_still_pins_an_edited_preview() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let at_c = run.row_center(&c);
        run.click_pos(at_c, egui::PointerButton::Primary);
        run.click_pos(at_c, egui::PointerButton::Primary);
        assert!(!run.app.tab().preview);
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        assert!(run.app.tab().preview);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        type_into(&mut run.app, "xx");
        assert!(run.app.tab().preview);
        let c_index = run
            .app
            .tabs
            .iter()
            .position(|tab| tab.doc.path() == Some(c.as_path()))
            .unwrap();
        run.app.remove_tab(c_index);
        run.frame(vec![]);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        assert!(text(&run.app).ends_with("xx"));
        assert!(
            run.app
                .tabs
                .iter()
                .all(|tab| tab.doc.path() != Some(c.as_path()))
        );
    }

    #[test]
    fn a_search_hit_lands_in_the_preview_without_moving_the_other_caret() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha stays\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "see token here\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.sidebar.visible = true;
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        run.click_tab("a.md");
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.app.jump_to(6);
        run.frame(vec![]);
        let kept = run.app.tab().code.selection();
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("token".into())]);
        run.wait_search();
        run.click_text("c.md  see token here");
        run.settle();
        assert!(run.app.tab().preview);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "token"
        );
        assert_eq!(run.app.tabs[0].doc.path(), Some(a.as_path()));
        assert_eq!(run.app.tabs[0].code.selection(), kept);
        assert!(
            run.app
                .tabs
                .iter()
                .all(|tab| tab.doc.path() != Some(b.as_path()))
        );
    }

    #[test]
    fn a_search_jump_survives_switching_away() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha stays\n").unwrap();
        fs::write(&c, "see token here\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.jump_to(6);
        run.frame(vec![]);
        let kept = run.app.tab().code.selection();
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("token".into())]);
        run.wait_search();
        let at = run
            .text_rect("c.md  see token here")
            .expect("the hit is on screen")
            .center();
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run.frame(vec![egui::Event::PointerMoved(at), press(true)]);
        run.frame(vec![press(false)]);
        assert!(
            run.app.pending_jump.is_some(),
            "the open frame does not apply the jump"
        );
        run.app.activate(0);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        assert_eq!(run.app.tab().code.selection(), kept);
        let opened = run
            .app
            .tabs
            .iter()
            .find(|tab| tab.doc.path() == Some(c.as_path()))
            .expect("the search hit stayed open");
        assert_eq!(
            opened.doc.slice(opened.code.selection().range()).as_ref(),
            "token"
        );
    }

    #[test]
    fn replacing_a_preview_drops_the_old_find_matches() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, format!("{}cat\n", "x".repeat(80))).unwrap();
        fs::write(&c, "no\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        run.key(egui::Key::F, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("cat".into())]);
        run.frame(vec![]);
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "cat"
        );
        let at_c = run.row_center(&c);
        run.click_pos(at_c, egui::PointerButton::Primary);
        assert_eq!(text(&run.app), "no\n");
        run.key(egui::Key::F3, egui::Modifiers::NONE);
        assert_eq!(text(&run.app), "no\n");
        let range = run.app.tab().code.selection().range();
        assert!(range.end <= run.app.tab().doc.len());
    }

    #[test]
    fn an_open_find_bar_searches_the_file_that_replaces_a_preview() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "cat in b\n").unwrap();
        fs::write(&c, "see cat here\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let at_b = run.row_center(&b);
        run.click_pos(at_b, egui::PointerButton::Primary);
        run.key(egui::Key::F, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("cat".into())]);
        run.frame(vec![]);
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "cat"
        );
        let at_c = run.row_center(&c);
        run.click_pos(at_c, egui::PointerButton::Primary);
        assert_eq!(text(&run.app), "see cat here\n");
        assert!(run.app.tab().find.match_count() > 0);
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "cat"
        );
    }

    #[test]
    fn ctrl_enter_and_a_middle_click_pin_a_search_hit() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.sidebar.visible = true;
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("b".into())]);
        run.wait_search();
        run.key(egui::Key::Enter, egui::Modifiers::COMMAND);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert!(!run.app.tab().preview);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("c".into())]);
        run.wait_search();
        run.click_text_button("c.md", egui::PointerButton::Middle);
        run.settle();
        assert_eq!(run.app.tabs.len(), 3);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        assert!(!run.app.tab().preview);
        assert!(
            run.app
                .tabs
                .iter()
                .any(|tab| tab.doc.path() == Some(b.as_path()) && !tab.preview)
        );
    }

    #[test]
    fn enter_while_search_is_debouncing_does_not_open_the_old_hit() {
        let dir = tempfile::tempdir().unwrap();
        let start = dir.path().join("start.md");
        fs::write(&start, "start\n").unwrap();
        fs::write(dir.path().join("alpha.md"), "one\n").unwrap();
        fs::write(dir.path().join("beta.md"), "two\n").unwrap();
        let mut run = Run::new(dir.path(), Some(start.clone()));
        run.app.sidebar.visible = true;
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("alpha".into())]);
        run.wait_search();
        let at = run
            .text_rect("alpha.md")
            .expect("the old hit is still on screen")
            .center();
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // The query change, the click on the old row, and Ctrl+Enter share
        // one frame, so the debounce clock cannot elapse between them.
        run.frame(vec![
            shortcut(egui::Key::A, egui::Modifiers::COMMAND),
            egui::Event::Text("beta".into()),
            egui::Event::PointerMoved(at),
            press(true),
            press(false),
            shortcut(egui::Key::Enter, egui::Modifiers::COMMAND),
        ]);
        assert_eq!(run.app.tab().doc.path(), Some(start.as_path()));
        assert_eq!(run.app.tabs.len(), 1);
        run.wait_search();
        // The click above leaves the query field, so Enter would not steer.
        // The new query's row is what opens once the debounce has elapsed.
        run.click_text("beta.md");
        run.settle();
        assert_eq!(
            run.app.tab().doc.path(),
            Some(dir.path().join("beta.md").as_path())
        );
        assert!(run.app.tab().preview);
    }

    #[test]
    fn a_match_in_an_edited_file_selects_the_moved_text() {
        let dir = tempfile::tempdir().unwrap();
        let beta = dir.path().join("beta.md");
        fs::write(&beta, "see token here\n").unwrap();
        let mut run = Run::new(dir.path(), Some(beta));
        run.app
            .tab_mut()
            .doc
            .apply(
                vec![inkmark_buffer::Edit::insert(0, "xx")],
                Selection::caret(0),
                Selection::caret(2),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        assert!(run.app.tab().doc.is_dirty());
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("token".into())]);
        run.wait_search();
        run.click_text("beta.md  see token here");
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "token"
        );
        assert_eq!(run.app.tab().code.selection().range(), 6..11);
    }

    #[test]
    fn a_changed_file_selects_the_match_text() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha.md");
        fs::write(&alpha, "hello\n").unwrap();
        let beta = dir.path().join("beta.md");
        fs::write(&beta, "see token here\n").unwrap();
        let mut run = Run::new(dir.path(), Some(alpha));
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("token".into())]);
        run.wait_search();
        fs::write(&beta, "xxsee token here\n").unwrap();
        run.click_text("beta.md  see token here");
        run.settle();
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "token"
        );
        assert_eq!(run.app.tab().code.selection().range(), 6..11);
    }

    #[test]
    fn reopening_search_lists_a_note_added_while_it_was_closed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.md"), "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(dir.path().to_path_buf()));
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("gamma".into())]);
        run.wait_search();
        assert!(run.text_rect("gamma.md").is_none());
        fs::write(dir.path().join("gamma.md"), "x\n").unwrap();
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.search.is_open());
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        assert!(run.app.search.is_open());
        run.wait_search();
        assert!(run.text_rect("gamma.md").is_some());
    }

    #[test]
    fn an_invalid_folder_pattern_stays_in_the_sidebar() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.md"), "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(dir.path().to_path_buf()));
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("(".into())]);
        run.click_text("Regex");
        assert!(run.app.search.error().is_some());
        assert!(run.text_rect("New file").is_none());
    }

    #[test]
    fn find_next_click_moves_on_the_frame_the_query_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one cat\ntwo cat\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.key(egui::Key::F, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("c".into())]);
        run.frame(vec![]);
        let at = run.text_rect("Next").expect("Next").center();
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // The query becomes "cat" and Next is clicked in this frame.
        run.frame(vec![
            egui::Event::PointerMoved(at),
            egui::Event::Text("at".into()),
            button(true),
            button(false),
        ]);
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection().range(), 12..15);
        assert_eq!(run.app.tab().find.match_index(), Some(2));
    }

    #[test]
    fn a_regex_find_selects_the_first_match_and_then_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one quickly\ntwo slowly\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.key(egui::Key::F, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text(r"\w+ly".into())]);
        run.frame(vec![]);
        run.click_text("Regex");
        run.wait_find();
        assert_eq!(run.app.tab().code.selection().range(), 4..11);
        assert_eq!(run.app.tab().find.match_count(), 2);
        assert_eq!(run.app.tab().find.match_index(), Some(1));
        assert_eq!(
            run.app
                .tab()
                .doc
                .slice(run.app.tab().code.selection().range())
                .as_ref(),
            "quickly"
        );
    }

    #[test]
    fn closing_with_unsaved_changes_asks_and_cancel_keeps_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path.clone()));
        type_into(&mut r.app, "two\n");
        r.close_window();
        assert_eq!(r.app.confirm, Some(Confirm::Close(r.app.tabs[0].id)));
        assert!(
            r.sent(&ViewportCommand::CancelClose),
            "the close is held back"
        );
        r.frame(vec![]);
        r.click_text("Cancel");
        assert!(r.app.confirm.is_none());
        r.frame(vec![]);
        assert!(!r.sent(&ViewportCommand::Close));
        assert_eq!(text(&r.app), "one\ntwo\n");
        // Escape cancels too.
        r.close_window();
        r.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(r.app.confirm.is_none());
        assert!(!r.sent(&ViewportCommand::Close));
    }

    #[test]
    fn closing_discards_or_saves_as_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        type_into(&mut r.app, "two\n");
        r.close_window();
        r.frame(vec![]);
        r.click_text("Discard");
        assert!(r.sent(&ViewportCommand::Close));
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\n", "nothing saved");

        let mut r = Run::new(dir.path(), Some(path.clone()));
        type_into(&mut r.app, "two\n");
        r.close_window();
        r.frame(vec![]);
        r.click_text("Save");
        r.wait_saves();
        assert!(r.sent(&ViewportCommand::Close));
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn closing_a_saved_document_doesnt_ask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path));
        r.close_window();
        assert!(r.app.confirm.is_none());
        assert!(!r.sent(&ViewportCommand::CancelClose));
    }

    #[test]
    fn closing_asks_about_a_dirty_tab_that_is_not_showing() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "unsaved");
        r.app.request_open(b.clone());
        r.frame(vec![]);
        assert_eq!(r.app.tab().doc.path(), Some(b.as_path()));
        assert!(r.app.confirm.is_none());
        r.close_window();
        assert_eq!(r.app.confirm, Some(Confirm::Close(r.app.tabs[0].id)));
        assert_eq!(r.app.tab().doc.path(), Some(a.as_path()));
        assert!(r.sent(&ViewportCommand::CancelClose));
        r.click_text("Cancel");
        assert!(r.app.confirm.is_none());
        assert!(r.app.after_save.is_empty());
        assert!(!r.sent(&ViewportCommand::Close));
        assert_eq!(tab_text(&r.app, 0), "a\nunsaved");
        r.app.save();
        r.wait_saves();
        assert!(!r.sent(&ViewportCommand::Close), "a later save stays open");
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nunsaved");
    }

    #[test]
    fn closing_saves_each_dirty_tab_before_the_window_goes() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();

        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "A");
        r.app.request_open(b.clone());
        type_into(&mut r.app, "B");
        r.app.request_open(c.clone());
        type_into(&mut r.app, "C");
        r.close_window();
        assert_eq!(r.app.confirm, Some(Confirm::CloseAll));
        assert_eq!(
            r.app.dirty_labels(),
            vec![
                a.display().to_string(),
                b.display().to_string(),
                c.display().to_string()
            ]
        );
        r.click_text("Save all");
        r.wait_saves();
        assert!(r.sent(&ViewportCommand::Close));
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nA");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\nB");
        assert_eq!(fs::read_to_string(&c).unwrap(), "c\nC");

        // Cancel stays, and a later save of one tab does not close the window.
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "A");
        r.app.request_open(b.clone());
        type_into(&mut r.app, "B");
        r.app.request_open(c.clone());
        type_into(&mut r.app, "C");
        r.close_window();
        r.frame(vec![]);
        r.click_text("Cancel");
        assert!(r.app.confirm.is_none());
        assert!(r.app.after_save.is_empty());
        assert!(!r.sent(&ViewportCommand::Close));
        assert_eq!(tab_text(&r.app, 0), "a\nA");
        assert_eq!(tab_text(&r.app, 1), "b\nB");
        assert_eq!(tab_text(&r.app, 2), "c\nC");
        r.app.save();
        r.wait_saves();
        assert!(!r.sent(&ViewportCommand::Close));
        assert_eq!(fs::read_to_string(&c).unwrap(), "c\nC");
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");

        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "A");
        r.app.request_open(b.clone());
        type_into(&mut r.app, "B");
        r.app.request_open(c.clone());
        type_into(&mut r.app, "C");
        r.close_window();
        r.click_text("Discard all");
        assert!(r.sent(&ViewportCommand::Close));
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\n");
        assert_eq!(fs::read_to_string(&c).unwrap(), "c\n");
    }

    #[test]
    fn opening_another_file_keeps_the_unsaved_tab() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "edit\n");
        r.app.request_open(b.clone());
        r.frame(vec![]);
        assert!(r.app.confirm.is_none());
        assert_eq!(r.app.tabs.len(), 2);
        assert_eq!(r.app.tab().doc.path(), Some(b.as_path()));
        assert_eq!(text(&r.app), "b\n");
        assert_eq!(tab_text(&r.app, 0), "a\nedit\n");
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");
    }

    #[test]
    fn keep_mine_and_reload_answer_a_change_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path.clone()));
        type_into(&mut r.app, "mine\n");
        fs::write(&path, "theirs\n").unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        r.click_text("Keep mine");
        assert!(r.app.tab().banner.is_none());
        r.check_disk_now();
        assert!(r.app.tab().banner.is_none(), "their version counts as seen");
        // Saving now writes ours over theirs, as chosen.
        r.app.save();
        r.wait_saves();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\nmine\n");

        type_into(&mut r.app, "more\n");
        fs::write(&path, "theirs again\n").unwrap();
        r.check_disk_now();
        r.click_text("Reload");
        assert_eq!(text(&r.app), "theirs again\n");
        assert!(r.app.tab().banner.is_none());
    }

    #[test]
    fn a_deleted_file_is_noticed_and_the_banner_dismissed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path.clone()));
        fs::remove_file(&path).unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskMissing)));
        r.click_text("Dismiss");
        assert!(r.app.tab().banner.is_none());
        r.check_disk_now();
        assert!(r.app.tab().banner.is_none(), "dismissed stays dismissed");
        // If a file appears there again, that's a change.
        fs::write(&path, "new\n").unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(text(&r.app), "one\n");
    }

    #[test]
    fn the_recent_list_opens_by_keyboard_or_click() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            dir.path().join("a.md"),
            dir.path().join("b.md"),
            dir.path().join("c.md"),
        );
        for p in [&a, &b, &c] {
            fs::write(p, "x\n").unwrap();
        }
        let mut r = Run::new(dir.path(), Some(a.clone()));
        for p in [&b, &c] {
            r.app.recent.add(p);
        }
        // c, b, a: Ctrl+R, Down, Enter opens b.
        r.key(egui::Key::R, egui::Modifiers::COMMAND);
        assert_eq!(r.app.recent_list, Some(0));
        r.key(egui::Key::ArrowDown, egui::Modifiers::NONE);
        r.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(r.app.recent_list.is_none());
        assert_eq!(r.app.tab().doc.path(), Some(b.as_path()));
        // Escape closes it; a click on a row opens that file.
        r.key(egui::Key::R, egui::Modifiers::COMMAND);
        r.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(r.app.recent_list.is_none());
        r.key(egui::Key::R, egui::Modifiers::COMMAND);
        r.frame(vec![]);
        r.click_text("c.md");
        assert_eq!(r.app.tab().doc.path(), Some(c.as_path()));
    }

    #[test]
    fn the_command_line_takes_paths_or_an_option() {
        let parse = |args: &[&str]| parse_args(args.iter().map(std::ffi::OsString::from));
        assert_eq!(parse(&[]), Ok(Command::Run(Vec::new())));
        assert_eq!(
            parse(&["notes.md"]),
            Ok(Command::Run(vec!["notes.md".into()]))
        );
        assert_eq!(
            parse(&["a.md", "b.md", "config.json"]),
            Ok(Command::Run(vec![
                "a.md".into(),
                "b.md".into(),
                "config.json".into(),
            ]))
        );
        assert_eq!(parse(&["--help"]), Ok(Command::Help));
        assert_eq!(parse(&["-h"]), Ok(Command::Help));
        assert_eq!(parse(&["notes.md", "-V"]), Ok(Command::Version));
        assert_eq!(parse(&["--version"]), Ok(Command::Version));
        assert_eq!(parse(&["--list-keys"]), Ok(Command::ListKeys));
        assert_eq!(parse(&["--bug-report"]), Ok(Command::BugReport));
        assert_eq!(parse(&["notes.md", "--bug-report"]), Ok(Command::BugReport));
        assert_eq!(
            parse(&["bug-report"]),
            Ok(Command::Run(vec!["bug-report".into()]))
        );
        assert_eq!(
            parse(&["--", "--bug-report"]),
            Ok(Command::Run(vec!["--bug-report".into()]))
        );
        // Files whose names start with `-`, after `--`; a lone `-` is a name.
        assert_eq!(
            parse(&["--", "--help", "-draft.md"]),
            Ok(Command::Run(vec!["--help".into(), "-draft.md".into()]))
        );
        assert_eq!(parse(&["-"]), Ok(Command::Run(vec!["-".into()])));
        assert!(
            parse(&["--frobnicate"])
                .unwrap_err()
                .contains("--frobnicate")
        );
        assert!(
            parse(&["notes.md", "--frobnicate"])
                .unwrap_err()
                .contains("--frobnicate")
        );
        assert_eq!(
            parse(&["a.md", "--", "-b.md", "--"]),
            Ok(Command::Run(vec![
                "a.md".into(),
                "-b.md".into(),
                "--".into()
            ]))
        );
    }

    #[test]
    fn font_settings_apply_and_report_missing_fonts() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path(), None);
        let config = dir.path().join("config.toml");
        fs::write(
            &config,
            "[font]\ncode = \"No Such Mono 123\"\ntext_size = 20\n",
        )
        .unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        app.apply_settings_from(Some(&config), |alias| {
            asked.borrow_mut().push(alias.to_owned());
            None
        });
        assert_eq!(app.tab().live().unwrap().font_size, 20.0);
        assert_eq!(app.tab().code.font_size, CODE_SIZE);
        assert!(
            app.error.as_deref().unwrap().contains("No Such Mono 123"),
            "{:?}",
            app.error
        );
        // The configured code font isn't installed, so it falls back to the
        // system's too.
        assert_eq!(
            *asked.borrow(),
            vec!["monospace".to_owned(), "sans-serif".to_owned()]
        );

        app.error = None;
        fs::write(&config, "[font]\ncode_size = \"big\"\n").unwrap();
        app.apply_settings_from(Some(&config), |_| None);
        assert!(app.error.as_deref().unwrap().contains("code_size"));
        assert_eq!(
            app.tab().live().unwrap().font_size,
            20.0,
            "a bad file keeps the last good settings"
        );
    }

    #[test]
    fn settings_fall_back_scale_and_clear_their_own_errors() {
        // Review of #30.
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path(), None);
        let Some(installed) = ["DejaVu Sans", "Noto Sans", "Liberation Sans"]
            .into_iter()
            .find(|f| app.fonts.borrow().has_family(f))
        else {
            return;
        };
        let system = |alias: &str| (alias == "sans-serif").then(|| installed.to_owned());
        let config = dir.path().join("config.toml");

        // A configured font that isn't installed falls back to the system's.
        fs::write(
            &config,
            "[font]\ntext = \"No Such Sans 123\"\ntext_size = 24\n",
        )
        .unwrap();
        app.apply_settings_from(Some(&config), system);
        assert_eq!(app.fonts.borrow().families().1, installed);
        assert!(
            app.error
                .as_deref()
                .unwrap()
                .contains("using the system font")
        );
        // Line height follows the size.
        assert_eq!(
            app.tab().live().unwrap().line_height,
            (24.0 * TEXT_LINE).round()
        );
        assert_eq!(app.tab().code.line_height, 21.0);

        // Fixed: the settings' own error goes away.
        fs::write(&config, "[font]\ntext_size = 24\n").unwrap();
        app.apply_settings_from(Some(&config), system);
        assert!(app.error.is_none(), "{:?}", app.error);

        // An unrelated error stays.
        app.error = Some("Couldn't save: disk full".into());
        app.apply_settings_from(Some(&config), system);
        assert_eq!(app.error.as_deref(), Some("Couldn't save: disk full"));

        // A file that exists but can't be read keeps the previous settings.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read_to_string(&config).is_err();
        app.error = None;
        app.apply_settings_from(Some(&config), system);
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
        if unreadable {
            assert!(
                app.error
                    .as_deref()
                    .unwrap()
                    .contains("keeping the previous")
            );
            assert_eq!(app.tab().live().unwrap().font_size, 24.0);
        }
        // A deleted file means defaults.
        fs::remove_file(&config).unwrap();
        app.apply_settings_from(Some(&config), system);
        assert_eq!(app.tab().live().unwrap().font_size, TEXT_SIZE);
        assert!(app.error.is_none());
    }

    #[test]
    fn editor_format_tables_on_leave_propagates_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.md");
        let second = dir.path().join("second.md");
        fs::write(&first, "| a | b |\n|---|---|\n| 1 | 2 |\n").unwrap();
        fs::write(&second, "| c | d |\n|---|---|\n| 3 | 4 |\n").unwrap();

        let mut app = app(dir.path(), Some(first));
        assert!(!app.tab().live().unwrap().format_tables_on_leave);

        let config = dir.path().join("config.toml");
        fs::write(&config, "[editor]\nformat_tables_on_leave = true\n").unwrap();
        app.apply_settings_from(Some(&config), |_| None);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert!(app.tab().live().unwrap().format_tables_on_leave);

        // Newly opened Markdown tabs inherit the active setting.
        app.push_tab(Document::open(&second).unwrap());
        assert_eq!(app.tabs.len(), 2);
        assert!(app.tabs[0].live().unwrap().format_tables_on_leave);
        assert!(app.tabs[1].live().unwrap().format_tables_on_leave);

        // A bad [editor] value reports an error and keeps the previous settings.
        fs::write(
            &config,
            "[font]\ncode_size = 18\n\n[editor]\nformat_tables_on_leave = \"yes\"\n\n[keys]\nbold = \"Ctrl+Shift+L\"\n",
        )
        .unwrap();
        app.apply_settings_from(Some(&config), |_| None);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("editor.format_tables_on_leave")),
            "{:?}",
            app.error
        );
        assert!(app.tabs[0].live().unwrap().format_tables_on_leave);
        assert!(app.tabs[1].live().unwrap().format_tables_on_leave);

        // Live reload back to false updates every open Markdown tab and clears the error.
        fs::write(&config, "[editor]\nformat_tables_on_leave = false\n").unwrap();
        app.apply_settings_from(Some(&config), |_| None);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert!(!app.tabs[0].live().unwrap().format_tables_on_leave);
        assert!(!app.tabs[1].live().unwrap().format_tables_on_leave);
    }

    #[test]
    fn app_open_and_save_without_edits_is_byte_identical() {
        let cases: &[(&str, &[u8])] = &[
            ("lf.md", b"# Title\n\nParagraph.\n"),
            ("crlf.md", b"# Title\r\n\r\nParagraph.\r\n"),
            ("bom_lf.md", b"\xEF\xBB\xBF# Title\n\nBody\n"),
            ("bom_crlf.md", b"\xEF\xBB\xBF# Title\r\n\r\nBody\r\n"),
            ("no_trailing_nl.md", b"# Title\n\nNo newline at EOF"),
            (
                "irregular_table.md",
                b"Intro.\n\n| a |   b   |\n|---|-------|\n| c |  d |\n\nAfter.\n",
            ),
        ];

        let dir = tempfile::tempdir().unwrap();
        for (name, raw) in cases {
            let path = dir.path().join(name);
            fs::write(&path, raw).unwrap();
            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.app.save();
            r.wait_saves();
            assert!(r.app.error.is_none(), "{name}: {:?}", r.app.error);
            assert_eq!(
                fs::read(&path).unwrap().as_slice(),
                *raw,
                "{name}: App open + save without edits must be byte-identical"
            );
        }
    }

    #[test]
    fn extra_shift_does_not_fire_a_shorter_app_shortcut() {
        // consume_shortcut treated Ctrl+Shift+M as Ctrl+M, and Ctrl+Shift+1
        // as Ctrl+1. Exact matching leaves both alone.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "word\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path));
        assert!(r.app.tab().code.show_minimap);
        r.key(
            egui::Key::M,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        assert!(r.app.tab().code.show_minimap);
        r.key(egui::Key::M, egui::Modifiers::COMMAND);
        assert!(!r.app.tab().code.show_minimap);

        r.app.focus_pane(&r.ctx, Pane::Live);
        r.key(
            egui::Key::Num1,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        assert!(r.app.tab().focus == Pane::Live);
        r.key(egui::Key::Num1, egui::Modifiers::COMMAND);
        assert!(r.app.tab().focus == Pane::Code);
    }

    #[test]
    fn a_pane_chord_on_a_former_app_key_is_not_eaten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "word\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path));
        let mut keys = keys::KeyMap::builtin();
        keys.set(Action::Bold, vec![keys::Chord::parse("Ctrl+E").unwrap()]);
        keys.set(Action::CycleMode, vec![]);
        r.app.keys = keys;
        r.app.install_keys();
        r.app
            .tab_mut()
            .code
            .set_selection(inkmark_buffer::Selection { anchor: 0, head: 4 });
        r.app.tab_mut().code.request_focus(&r.ctx);
        r.key(egui::Key::E, egui::Modifiers::COMMAND);
        assert!(r.app.mode == Mode::Split, "cycle_mode was unbound");
        assert_eq!(text(&r.app), "**word**\n");
    }

    fn select_word(r: &mut Run) {
        let start = text(&r.app).find("word").unwrap();
        r.app
            .tab_mut()
            .code
            .set_selection(inkmark_buffer::Selection {
                anchor: start,
                head: start + 4,
            });
        r.app.tab_mut().code.request_focus(&r.ctx);
    }

    #[test]
    fn config_keys_rebind_live_and_a_bad_file_keeps_the_last_good_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "word\n").unwrap();
        let config = dir.path().join("config.toml");
        let mut r = Run::new(dir.path(), Some(path));

        // A chord that doesn't parse is reported; the font still applies
        // and bold stays on Ctrl+B.
        fs::write(&config, "[font]\ntext_size = 20\n[keys]\nbold = \"nope\"\n").unwrap();
        r.app.apply_settings_from(Some(&config), |_| None);
        assert_eq!(r.app.tab().live().unwrap().font_size, 20.0);
        assert!(
            r.app.error.as_deref().unwrap().contains("keys.bold"),
            "{:?}",
            r.app.error
        );
        select_word(&mut r);
        r.key(egui::Key::B, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "**word**\n");

        // A real rebind replaces it, and an empty list unbinds the mode cycle.
        r.key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "word\n");
        fs::write(&config, "[keys]\nbold = \"Ctrl+L\"\ncycle_mode = []\n").unwrap();
        r.app.apply_settings_from(Some(&config), |_| None);
        assert!(r.app.error.is_none(), "{:?}", r.app.error);
        select_word(&mut r);
        r.key(egui::Key::B, egui::Modifiers::COMMAND);
        r.key(egui::Key::E, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "word\n");
        assert!(r.app.mode == Mode::Split);
        r.key(egui::Key::L, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "**word**\n");

        // Syntax that doesn't parse keeps those bindings.
        fs::write(&config, "[keys").unwrap();
        r.app.apply_settings_from(Some(&config), |_| None);
        assert!(
            r.app
                .error
                .as_deref()
                .unwrap()
                .contains("keeping the previous")
        );
        select_word(&mut r);
        r.key(egui::Key::L, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "word\n");

        // The watched file is re-read, and unbinding bold takes Ctrl+L away.
        r.app.font_files = vec![Some(config.clone())];
        r.app.font_stamps = vec![Some(std::time::SystemTime::UNIX_EPOCH)];
        fs::write(&config, "[keys]\nbold = []\n").unwrap();
        r.check_disk_now();
        assert!(r.app.error.is_none(), "{:?}", r.app.error);
        select_word(&mut r);
        r.key(egui::Key::L, egui::Modifiers::COMMAND);
        r.key(egui::Key::B, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "word\n");
    }

    #[test]
    fn a_conflicting_key_keeps_the_default_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "word\n").unwrap();
        let config = dir.path().join("config.toml");
        let mut r = Run::new(dir.path(), Some(path));
        // italic takes link's chord, so it snaps back, and bold can only
        // sit on Ctrl+I while italic is away.
        fs::write(&config, "[keys]\nbold = \"Ctrl+I\"\nitalic = \"Ctrl+K\"\n").unwrap();
        r.app.apply_settings_from(Some(&config), |_| None);
        let error = r.app.error.as_deref().unwrap();
        assert!(error.contains("keys.bold"), "{error}");
        assert!(error.contains("keys.italic"), "{error}");
        select_word(&mut r);
        r.key(egui::Key::B, egui::Modifiers::COMMAND);
        assert_eq!(text(&r.app), "**word**\n");
    }

    #[test]
    fn alt_shift_left_moves_a_table_column_instead_of_going_back() {
        // egui matches Alt+Shift+Left as Alt+Left (Back) unless told not to.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.md");
        fs::write(&path, "| a | b |\n|---|---|\n| c | d |\n").unwrap();
        let mut r = Run::new(dir.path(), Some(path));
        r.app.back.push(Place {
            path: None,
            offset: 0,
        });
        r.app.tab_mut().focus = Pane::Live;
        r.app.tab_mut().live_mut().unwrap().request_focus(&r.ctx);
        r.app.jump_to(text(&r.app).find('d').unwrap());
        r.frame(vec![]);
        r.key(
            egui::Key::ArrowLeft,
            egui::Modifiers::ALT.plus(egui::Modifiers::SHIFT),
        );
        assert_eq!(r.app.back.len(), 1, "Back wasn't taken");
        assert!(text(&r.app).contains("| d   | c   |"), "{}", text(&r.app));
    }

    #[test]
    fn alt_right_goes_forward_again_until_a_new_link_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "Claim[^1] and[^2].\n\n[^1]: One.\n\n[^2]: Two.\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.jump_to(2);
        app.follow(offset_of(&app, "[^1]"));
        let note = offset_of(&app, "One.");
        assert_eq!(app.selection().head, note);
        let alt = |key| shortcut(key, egui::Modifiers::ALT);
        drive(&ctx, &mut app, &mut time, vec![alt(egui::Key::ArrowLeft)]);
        assert_eq!(app.selection().head, 2);
        drive(&ctx, &mut app, &mut time, vec![alt(egui::Key::ArrowRight)]);
        assert_eq!(app.selection().head, note, "forward to the note again");
        drive(&ctx, &mut app, &mut time, vec![alt(egui::Key::ArrowLeft)]);
        // Following another link drops the way forward.
        app.follow(offset_of(&app, "[^2]"));
        assert!(app.forward.is_empty());
        drive(&ctx, &mut app, &mut time, vec![alt(egui::Key::ArrowRight)]);
        assert_eq!(app.selection().head, offset_of(&app, "Two."));
    }

    #[test]
    fn a_link_to_a_safe_document_opens_in_the_default_app() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "[chart](chart.pdf) [tool](tool.sh) [bin](app.exe)\n").unwrap();
        fs::write(dir.path().join("chart.pdf"), "").unwrap();
        fs::write(dir.path().join("tool.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::write(dir.path().join("app.exe"), "").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.follow(offset_of(&app, "chart"));
        assert_eq!(
            app.opened_urls,
            vec![dir.path().join("chart.pdf").display().to_string()]
        );
        app.follow(offset_of(&app, "bin"));
        assert_eq!(app.opened_urls.len(), 1, "a binary isn't opened externally");
        assert!(app.hint.as_ref().unwrap().0.contains("app.exe"));
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
        // Source scripts preview inside inkmark read-only, never externally.
        app.follow(offset_of(&app, "tool"));
        assert_eq!(app.opened_urls.len(), 1, "a script isn't opened externally");
        assert!(matches!(
            app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert!(same_file(
            app.tab().doc.path().unwrap(),
            &dir.path().join("tool.sh")
        ));
    }

    #[test]
    fn relative_tab_path_uses_browser_root_and_canonicalizes_dash_document() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let dash_pdf = dir.path().join("--help.pdf");
        fs::write(&a, "[doc](--help.pdf)\n").unwrap();
        fs::write(&dash_pdf, "").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a));
        app.tabs[0].doc.set_path(PathBuf::from("note.md"));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.follow(offset_of(&app, "doc"));
        assert_eq!(
            app.opened_urls,
            vec![dash_pdf.canonicalize().unwrap().display().to_string()]
        );

        // Defense-in-depth guard refuses any leading-dash external target directly.
        assert!(!is_safe_external_target(std::ffi::OsStr::new("--help")));
        assert!(is_safe_external_target(std::ffi::OsStr::new(
            "/tmp/--help.pdf"
        )));
        assert!(is_safe_external_target(std::ffi::OsStr::new(
            "https://example.org"
        )));
        app.open_external("--help");
        assert_eq!(app.opened_urls.len(), 1);
        assert!(app.hint.as_ref().unwrap().0.contains("starts with '-'"));
    }

    #[test]
    fn history_changes_only_when_a_navigation_lands() {
        // Review of #33. History updates once the other file is on screen.
        // A place whose file is gone is refused and stays on the stack.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "[next](b.md)\n").unwrap();
        fs::write(&b, "# B\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        type_into(&mut app, "draft");
        app.follow(1);
        assert!(app.confirm.is_none(), "opening another file keeps this tab");
        settle(&ctx, &mut app, &mut time);
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert!(
            app.back
                .iter()
                .any(|place| place.path.as_deref() == Some(a.as_path())),
            "leaving a.md is recorded once b.md is open"
        );
        assert!(app.forward.is_empty());
        assert!(tab_text(&app, 0).contains("draft"));

        let gone = Place {
            path: Some(dir.path().join("gone.md")),
            offset: 0,
        };
        app.forward.push(gone.clone());
        let back = app.back.clone();
        app.go_forward();
        assert_eq!(app.forward, vec![gone]);
        assert_eq!(app.back, back);
        assert_eq!(app.tab().doc.path(), Some(b.as_path()));
        assert!(hint(&app).contains("gone.md"));
    }

    #[test]
    fn clicking_an_outline_heading_jumps_both_panes_and_goes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Alpha\n\nbody\n\n## Beta\n\nend\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let start = run.app.selection().head;
        let alpha = text(&run.app).find("Alpha").unwrap();
        let beta = text(&run.app).find("Beta").unwrap();
        let beta_row = run.text_rect("Beta").expect("Beta");
        assert!(
            beta_row.left() > 700.0,
            "the outline draws Beta, {beta_row:?}"
        );

        run.click_text("Beta");
        assert_eq!(run.app.tab().code.selection(), Selection::caret(beta));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(beta)
        );

        run.click_text("Alpha");
        assert_eq!(run.app.tab().code.selection(), Selection::caret(alpha));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(alpha)
        );

        run.key(egui::Key::ArrowLeft, egui::Modifiers::ALT);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(beta));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(beta)
        );
        run.key(egui::Key::ArrowLeft, egui::Modifiers::ALT);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(start));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(start)
        );

        run.click_text("Beta");
        run.frame(vec![egui::Event::Text("Q".into())]);
        assert!(text(&run.app).contains("QBeta"), "{}", text(&run.app));
        let edited = run.text_rect("QBeta").expect("QBeta");
        assert!(
            edited.left() > 700.0,
            "the outline shows the edited heading, {edited:?}"
        );
    }

    #[test]
    fn the_outline_stays_when_the_sidebar_is_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Alpha\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        let title = run.text_rect("Outline").expect("Outline");
        let row = run.text_rect("Alpha").expect("Alpha");
        assert!(title.left() > 700.0, "{title:?}");
        assert!(row.left() > 700.0, "{row:?}");
    }

    #[test]
    fn the_outline_toggle_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Alpha\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        assert!(run.text_rect("Outline").is_some());
        assert!(run.text_rect("«").is_some());
        assert!(run.text_rect("»").is_some());

        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::B, shift);
        assert!(!run.app.layout.outline_visible);
        assert!(run.text_rect("Outline").is_none());
        let stored = fs::read_to_string(dir.path().join("layout")).unwrap();
        assert_eq!(stored.lines().nth(5), Some("0"), "{stored}");

        let ctx = egui::Context::default();
        let hidden = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(!hidden.layout.outline_visible);
        assert_eq!(hidden.layout.outline_width, outline::PREFERRED_WIDTH);

        run.click_text("»");
        assert!(run.app.layout.outline_visible);
        assert!(run.text_rect("Outline").is_some());
        run.click_text("«");
        assert!(!run.app.sidebar.visible);
        assert!(run.text_rect("All files").is_none());
        run.click_text("«");
        assert!(run.app.sidebar.visible);
        assert!(run.text_rect("All files").is_some());
    }

    #[test]
    fn f1_lists_the_keys_in_effect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(run.app.show_keys);
        for _ in 0..3 {
            if run.text_rect("Key bindings").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        assert!(run.text_rect("Key bindings").is_some());
        assert!(run.text_rect("Filter by name or key").is_some());
        assert!(run.text_rect("File").is_some());
        assert!(run.text_rect("Ctrl+O").is_some());
        assert!(run.text_rect("Open a file").is_some());
        assert!(run.text_rect("Ctrl+S").is_some());
        assert!(run.text_rect("Esc or Ctrl+/, F1 closes").is_some());
        assert_eq!(
            run.app.keys.shortcut_text(Action::ToggleOutline),
            "Ctrl+Shift+B"
        );
        assert_eq!(
            run.app.keys.shortcut_text(Action::NewFolder),
            "Ctrl+Shift+N"
        );
        assert_eq!(run.app.keys.shortcut_text(Action::ShowKeys), "Ctrl+/, F1");

        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
        assert!(run.text_rect("Key bindings").is_none());

        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(run.app.show_keys);
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
    }

    #[test]
    fn the_key_overlay_filters_and_returns_focus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        assert!(run.app.tab().code.has_focus(&run.ctx));

        run.key(egui::Key::Slash, egui::Modifiers::COMMAND);
        assert!(run.app.show_keys);
        // A modal's first frame only measures. The list is painted after that.
        for _ in 0..3 {
            if run.text_rect("Key bindings").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        assert!(run.text_rect("Key bindings").is_some());
        assert!(run.text_rect("Filter by name or key").is_some());
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter"))),
            "the filter takes focus when the list opens"
        );
        // A later frame must not ask for focus again, and must not hand
        // the keyboard back to the pane while the list is open.
        run.frame(vec![]);
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter"))),
            "the filter keeps focus"
        );
        assert!(!run.app.tab().code.has_focus(&run.ctx));
        assert!(run.text_rect("File").is_some());
        assert!(run.text_rect("Ctrl+O").is_some());
        assert!(run.text_rect("Open a file").is_some());
        // Tabs follows File. Edit and the later groups sit below the fold
        // until the filter brings them up.
        assert!(run.text_rect("Tabs").is_some());
        assert_eq!(text(&run.app), "hello\n");

        run.frame(vec![egui::Event::Text("reopen".into())]);
        assert_eq!(run.app.keys_query, "reopen");
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter")))
        );
        assert_eq!(text(&run.app), "hello\n");
        assert!(run.text_rect("Tabs").is_some());
        assert!(run.text_rect("Reopen the closed tab").is_some());
        assert!(run.text_rect("Ctrl+Shift+T").is_some());
        assert!(run.text_rect("Toggle bold").is_none());
        assert!(run.text_rect("Edit").is_none());
        assert!(run.text_rect("File").is_none());

        run.app.keys_query = "cycle".into();
        run.frame(vec![]);
        assert!(run.text_rect("View/Layout").is_some());
        assert!(run.text_rect("Ctrl+E").is_some());
        assert!(run.text_rect("Cycle split, code, and live").is_some());
        assert!(run.text_rect("Reopen the closed tab").is_none());

        run.app.keys_query = "ctrl+click".into();
        run.frame(vec![]);
        assert!(run.text_rect("Minimap/Mouse").is_some());
        assert!(run.text_rect("Ctrl+click").is_some());
        assert!(run.text_rect("Follow a link, in a preview tab").is_some());

        run.app.keys_query = "middle".into();
        run.frame(vec![]);
        assert!(run.text_rect("Middle click a tab").is_some());
        assert!(run.text_rect("Middle click a link").is_some());
        assert!(run.text_rect("Middle click a search result").is_some());
        assert!(
            run.text_rect("Open the search result in a pinned tab")
                .is_some()
        );
        assert!(run.text_rect("Follow a link, in a pinned tab").is_some());

        // The same chord is two rows: the editor toggles a task, search pins.
        run.app.keys_query = "ctrl+enter".into();
        run.frame(vec![]);
        assert!(run.text_rect("Toggle the line's task checkbox").is_some());
        assert!(
            run.text_rect("Open the selected folder-search result in a pinned tab")
                .is_some()
        );
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter")))
        );

        run.app.keys_query = "zzzzz".into();
        run.frame(vec![]);
        assert!(run.text_rect("No matching shortcuts").is_some());
        assert!(run.text_rect("Ctrl+O").is_none());

        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
        assert!(run.text_rect("Key bindings").is_none());
        assert!(run.app.tab().code.has_focus(&run.ctx));
        // The arrow stays in the pane, and the next character lands there
        // (CRO-128: a fresh focus request would drop the arrow lock).
        let before = run.app.tab().code.selection();
        run.key(egui::Key::ArrowRight, egui::Modifiers::NONE);
        assert!(run.app.tab().code.has_focus(&run.ctx));
        assert_ne!(run.app.tab().code.selection(), before);
        run.frame(vec![egui::Event::Text("Z".into())]);
        assert_eq!(text(&run.app), "hZello\n");
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // Key text matches, and the same chord closes.
        run.key(egui::Key::Slash, egui::Modifiers::COMMAND);
        assert!(run.app.show_keys);
        assert!(run.app.keys_query.is_empty());
        for _ in 0..3 {
            if run.text_rect("Filter by name or key").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter")))
        );
        run.frame(vec![egui::Event::Text("alt+1".into())]);
        assert!(run.text_rect("Switch to tab 1").is_some());
        assert!(run.text_rect("Toggle bold").is_none());
        assert!(run.text_rect("Reopen the closed tab").is_none());
        run.key(egui::Key::Slash, egui::Modifiers::COMMAND);
        assert!(!run.app.show_keys);
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // The live pane gets its own focus back, lock included.
        run.app.focus_pane(&run.ctx, Pane::Live);
        run.frame(vec![]);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(run.app.show_keys);
        run.frame(vec![]);
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter")))
        );
        assert!(!run.app.tab().live().unwrap().has_focus(&run.ctx));
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        let before = run.app.tab().live().unwrap().selection();
        run.key(egui::Key::ArrowRight, egui::Modifiers::NONE);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        assert_ne!(run.app.tab().live().unwrap().selection(), before);
        run.frame(vec![egui::Event::Text("Q".into())]);
        assert!(text(&run.app).contains('Q'));
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
    }

    /// Escape closes the list even when config binds it to an app action.
    /// That action must not run: the key is left for the overlay.
    #[test]
    fn escape_closes_the_overlay_when_save_is_bound_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path.clone()));
        run.frame(vec![egui::Event::Text("X".into())]);
        assert!(run.app.tab().doc.is_dirty());
        run.app
            .keys
            .set(Action::Save, vec![keys::Chord::parse("Escape").unwrap()]);
        run.app.install_keys();
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(run.app.show_keys);
        for _ in 0..3 {
            if run.text_rect("Key bindings").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter")))
        );
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
        assert!(run.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello\n");
        assert!(run.app.error.is_none());
        assert!(run.app.tab().code.has_focus(&run.ctx));
    }

    /// The e2e window is 480×320. The list has to fit that, not a fixed 640×420.
    #[test]
    fn the_key_overlay_fits_the_e2e_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let size = egui::vec2(480.0, 320.0);
        run.frame_sized(vec![shortcut(egui::Key::F1, egui::Modifiers::NONE)], size);
        assert!(run.app.show_keys);
        for _ in 0..4 {
            run.frame_sized(vec![], size);
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        for label in [
            "Key bindings",
            "Filter by name or key",
            "Esc or Ctrl+/, F1 closes",
        ] {
            let rect = run
                .text_rect(label)
                .unwrap_or_else(|| panic!("{label} isn't on screen"));
            assert!(
                screen.contains_rect(rect),
                "{label} {rect:?} falls outside {screen:?}"
            );
        }
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("keys_filter")))
        );
    }

    /// Ctrl+Shift+/ opens the cheatsheet. Escape and the same chord close
    /// it, and the pane that had the keyboard gets it back, arrow lock
    /// included (CRO-128). A click inserts the row and leaves the sheet open.
    #[test]
    fn the_syntax_cheatsheet_opens_closes_and_returns_focus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path.clone()));
        assert!(run.app.tab().code.has_focus(&run.ctx));

        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::Slash, shift);
        assert!(run.app.show_syntax);
        assert!(!run.app.show_keys);
        for _ in 0..4 {
            let painted = run.text_rect("Markdown syntax").is_some()
                && run
                    .app
                    .syntax
                    .row_rects()
                    .first()
                    .is_some_and(|rect| rect.height() > 8.0);
            let focused = run
                .ctx
                .memory(|m| m.has_focus(egui::Id::unique("syntax_sheet")));
            if painted && focused {
                break;
            }
            run.frame(vec![]);
        }
        assert!(run.text_rect("Markdown syntax").is_some());
        assert!(run.text_rect("Syntax").is_some());
        assert!(run.text_rect("Rendered").is_some());
        assert!(
            run.text_rect("Esc or Ctrl+Shift+/ closes. Click a row to insert it.")
                .is_some()
        );
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("syntax_sheet"))),
            "the cheatsheet takes focus"
        );
        assert!(!run.app.tab().code.has_focus(&run.ctx));
        assert!(
            run.app
                .syntax
                .row_rects()
                .first()
                .is_some_and(|rect| rect.height() > 8.0),
            "a row was drawn"
        );

        // Keys behind the sheet do not edit the note.
        run.frame(vec![egui::Event::Text("Z".into())]);
        assert_eq!(text(&run.app), "hello\n");

        let row = run.app.syntax.row_rects()[0];
        run.click_pos(row.center(), egui::PointerButton::Primary);
        assert!(
            run.app.show_syntax,
            "a click inserts and leaves the sheet open"
        );
        assert!(
            text(&run.app).starts_with("# Heading\n"),
            "{}",
            text(&run.app)
        );
        assert!(text(&run.app).contains("hello"));

        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_syntax);
        assert!(run.text_rect("Markdown syntax").is_none());
        assert!(run.app.tab().code.has_focus(&run.ctx));
        let before = run.app.tab().code.selection();
        run.key(egui::Key::ArrowRight, egui::Modifiers::NONE);
        assert!(run.app.tab().code.has_focus(&run.ctx));
        assert_ne!(run.app.tab().code.selection(), before);
        run.frame(vec![egui::Event::Text("Z".into())]);
        assert!(text(&run.app).contains('Z'));
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // The same chord closes, and focus comes back.
        run.key(egui::Key::Slash, shift);
        assert!(run.app.show_syntax);
        run.key(egui::Key::Slash, shift);
        assert!(!run.app.show_syntax);
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // The live pane gets its own focus back, lock included.
        run.app.focus_pane(&run.ctx, Pane::Live);
        run.frame(vec![]);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        run.key(egui::Key::Slash, shift);
        assert!(run.app.show_syntax);
        for _ in 0..4 {
            if run
                .ctx
                .memory(|m| m.has_focus(egui::Id::unique("syntax_sheet")))
            {
                break;
            }
            run.frame(vec![]);
        }
        assert!(!run.app.tab().live().unwrap().has_focus(&run.ctx));
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_syntax);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        let before = run.app.tab().live().unwrap().selection();
        run.key(egui::Key::ArrowRight, egui::Modifiers::NONE);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        assert_ne!(run.app.tab().live().unwrap().selection(), before);
        run.frame(vec![egui::Event::Text("Q".into())]);
        assert!(text(&run.app).contains('Q'));
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));

        // Listed in the key-binding overlay.
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(run.app.show_keys);
        for _ in 0..3 {
            if run.text_rect("Filter by name or key").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        run.frame(vec![egui::Event::Text("cheatsheet".into())]);
        assert!(
            run.text_rect("Show or hide the Markdown syntax cheatsheet")
                .is_some()
        );
        assert!(run.text_rect("Ctrl+Shift+/").is_some());
        assert!(run.text_rect("Toggle bold").is_none());
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));

        // Escape closes the sheet and does not Save, even when Save is Escape.
        run.app.focus_pane(&run.ctx, Pane::Code);
        run.frame(vec![]);
        run.app
            .keys
            .set(Action::Save, vec![keys::Chord::parse("Escape").unwrap()]);
        run.app.install_keys();
        run.key(egui::Key::Slash, shift);
        assert!(run.app.show_syntax);
        for _ in 0..3 {
            if run.text_rect("Markdown syntax").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_syntax);
        assert!(run.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello\n");
        assert!(text(&run.app).contains("# Heading"));
        assert!(run.app.tab().code.has_focus(&run.ctx));
    }

    /// A click replaces the selection, not only an empty caret. Undo puts
    /// the replaced text and that selection back.
    #[test]
    fn a_cheatsheet_row_replaces_the_selection_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        // "ell", with the head before the anchor, so undo must restore both ends.
        let selected = Selection { anchor: 4, head: 1 };
        run.app.tab_mut().code.set_selection(selected);

        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::Slash, shift);
        assert!(run.app.show_syntax);
        for _ in 0..4 {
            let painted = run
                .app
                .syntax
                .row_rects()
                .first()
                .is_some_and(|rect| rect.height() > 8.0);
            let focused = run
                .ctx
                .memory(|m| m.has_focus(egui::Id::unique("syntax_sheet")));
            if painted && focused {
                break;
            }
            run.frame(vec![]);
        }
        assert!(
            run.ctx
                .memory(|m| m.has_focus(egui::Id::unique("syntax_sheet")))
        );
        assert_eq!(run.app.tab().code.selection(), selected);
        assert_eq!(text(&run.app), "hello\n");

        let row = run.app.syntax.row_rects()[0];
        run.click_pos(row.center(), egui::PointerButton::Primary);
        let snippet = inkmark_view::parsed_samples()[0].source;
        assert_eq!(snippet, "# Heading\n");
        assert!(run.app.show_syntax, "a click leaves the sheet open");
        assert_eq!(text(&run.app), format!("h{snippet}o\n"));
        assert_eq!(
            run.app.selection(),
            Selection::caret(1 + snippet.len()),
            "the caret sits after the snippet that replaced the selection"
        );

        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_syntax);
        assert!(run.app.tab().code.has_focus(&run.ctx));
        run.key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(text(&run.app), "hello\n");
        assert_eq!(run.app.tab().code.selection(), selected);
    }

    /// The e2e window is 480×320. The cheatsheet has to fit that.
    #[test]
    fn the_syntax_cheatsheet_fits_the_e2e_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let size = egui::vec2(480.0, 320.0);
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.frame_sized(vec![shortcut(egui::Key::Slash, shift)], size);
        assert!(run.app.show_syntax);
        for _ in 0..4 {
            run.frame_sized(vec![], size);
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        for label in [
            "Markdown syntax",
            "Syntax",
            "Rendered",
            "Esc or Ctrl+Shift+/ closes. Click a row to insert it.",
        ] {
            let rect = run
                .text_rect(label)
                .unwrap_or_else(|| panic!("{label} isn't on screen"));
            assert!(
                screen.contains_rect(rect),
                "{label} {rect:?} falls outside {screen:?}"
            );
        }
    }

    /// Folder search reads `pin_search_result`. Rebinding it changes the
    /// chord the field consumes, and the overlay shows that same chord.
    #[test]
    fn folder_search_reads_the_pin_binding() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha.md");
        let beta = dir.path().join("beta.md");
        let gamma = dir.path().join("gamma.md");
        fs::write(&alpha, "hello\n").unwrap();
        fs::write(&beta, "token\n").unwrap();
        fs::write(&gamma, "other\n").unwrap();
        let mut run = Run::new(dir.path(), Some(alpha));
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("beta".into())]);
        run.wait_search();
        run.key(egui::Key::Enter, egui::Modifiers::COMMAND);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(beta.as_path()));
        assert!(!run.app.tab().preview);
        assert_eq!(text(&run.app), "token\n");

        run.app.keys.set(
            Action::PinSearchResult,
            vec![keys::Chord::parse("Ctrl+J").unwrap()],
        );
        run.app.install_keys();
        assert_eq!(
            run.app.keys.shortcut_text(Action::PinSearchResult),
            "Ctrl+J"
        );
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("gamma".into())]);
        run.wait_search();
        assert!(
            run.text_rect("gamma.md").is_some(),
            "the new query replaced the old one"
        );
        run.key(egui::Key::Enter, egui::Modifiers::COMMAND);
        assert!(
            run.app
                .tabs
                .iter()
                .all(|tab| tab.doc.path() != Some(gamma.as_path()))
        );
        assert_eq!(run.app.tab().doc.path(), Some(beta.as_path()));
        assert_eq!(text(&run.app), "token\n");
        run.key(egui::Key::J, egui::Modifiers::COMMAND);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(gamma.as_path()));
        assert!(!run.app.tab().preview);
        assert_eq!(text(&run.app), "other\n");

        run.key(egui::Key::F1, egui::Modifiers::NONE);
        for _ in 0..3 {
            if run.text_rect("Filter by name or key").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        run.frame(vec![egui::Event::Text("ctrl+j".into())]);
        assert!(
            run.text_rect("Open the selected folder-search result in a pinned tab")
                .is_some()
        );
        assert!(run.text_rect("Ctrl+J").is_some());
        assert!(run.text_rect("Toggle the line's task checkbox").is_none());
    }

    /// Enter opens an unpinned preview. Binding that key, or Escape, to
    /// `pin_search_result` runs the binding. The hardcoded key must not
    /// take the event first.
    #[test]
    fn search_bindings_on_enter_and_escape_are_not_shadowed() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha.md");
        let beta = dir.path().join("beta.md");
        let gamma = dir.path().join("gamma.md");
        fs::write(&alpha, "hello\n").unwrap();
        fs::write(&beta, "beta token\n").unwrap();
        fs::write(&gamma, "gamma token\n").unwrap();
        let mut run = Run::new(dir.path(), Some(alpha));
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);

        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("beta".into())]);
        run.wait_search();
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(beta.as_path()));
        assert!(run.app.tab().preview);
        assert!(run.app.search.is_open());
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.search.is_open());
        assert_eq!(run.app.tab().doc.path(), Some(beta.as_path()));

        let applied = keys::KeyMap::apply(&[("pin_search_result".into(), vec!["Enter".into()])]);
        assert!(applied.errors.is_empty(), "{:?}", applied.errors);
        run.app.keys = applied.map;
        run.app.install_keys();
        assert_eq!(run.app.keys.shortcut_text(Action::PinSearchResult), "Enter");
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("gamma".into())]);
        run.wait_search();
        assert!(run.text_rect("gamma.md").is_some());
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(gamma.as_path()));
        assert!(
            !run.app.tab().preview,
            "Enter is the pin chord, so the hit is not a preview"
        );
        assert!(run.app.search.is_open());

        run.key(egui::Key::F1, egui::Modifiers::NONE);
        for _ in 0..3 {
            if run.text_rect("Filter by name or key").is_some() {
                break;
            }
            run.frame(vec![]);
        }
        run.frame(vec![egui::Event::Text("pinned tab".into())]);
        assert!(
            run.text_rect("Open the selected folder-search result in a pinned tab")
                .is_some()
        );
        assert!(run.text_rect("Enter").is_some());
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);

        let applied = keys::KeyMap::apply(&[("pin_search_result".into(), vec!["Escape".into()])]);
        assert!(applied.errors.is_empty(), "{:?}", applied.errors);
        run.app.keys = applied.map;
        run.app.install_keys();
        assert_eq!(
            run.app.keys.shortcut_text(Action::PinSearchResult),
            "Escape"
        );
        run.key(egui::Key::F, shift);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("beta".into())]);
        run.wait_search();
        assert!(run.text_rect("beta.md").is_some());
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        run.settle();
        assert!(
            run.app.search.is_open(),
            "Escape is the pin chord, so it does not close the bar"
        );
        assert_eq!(run.app.tab().doc.path(), Some(beta.as_path()));
        assert!(!run.app.tab().preview);
    }

    #[test]
    fn a_new_folder_is_created_beside_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let chapter = notes.join("chapter");
        fs::create_dir_all(&chapter).unwrap();
        fs::write(notes.join("a.md"), "a\n").unwrap();
        let mut run = Run::new(dir.path(), Some(notes.join("a.md")));
        let start = Instant::now();
        while run.app.browser.row_rect(&chapter).is_none() {
            run.frame(vec![]);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "chapter was not listed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        run.click_text("chapter");
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::N, shift);
        let prompt = run
            .app
            .new_folder
            .as_ref()
            .expect("Ctrl+Shift+N opens the prompt");
        assert_eq!(prompt.dir, chapter);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(
            run.app.new_folder.as_ref().unwrap().error.as_deref(),
            Some("Enter a folder name.")
        );
        assert!(!chapter.join("Pics").exists());

        run.frame(vec![egui::Event::Text("Pics".into())]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        let created = chapter.join("Pics");
        assert!(created.is_dir());
        assert!(run.app.new_folder.is_none());
        let start = Instant::now();
        while run.app.browser.row_rect(&created).is_none() {
            run.frame(vec![]);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "Pics was not listed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        run.click_text("chapter");
        run.click_text("⊞");
        assert_eq!(run.app.new_folder.as_ref().unwrap().dir, chapter);
        run.frame(vec![egui::Event::Text("Pics".into())]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(
            run.app
                .new_folder
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("already exists")
        );
        run.app.new_folder.as_mut().unwrap().name = "a/b".into();
        run.app.new_folder.as_mut().unwrap().error = None;
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(
            run.app.new_folder.as_ref().unwrap().error.as_deref(),
            Some("A folder name can't contain / or \\, or be . or ..")
        );
        assert!(!chapter.join("a").exists());
        run.app.new_folder.as_mut().unwrap().name = "..".into();
        run.app.new_folder.as_mut().unwrap().error = None;
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert_eq!(
            run.app.new_folder.as_ref().unwrap().error.as_deref(),
            Some("A folder name can't contain / or \\, or be . or ..")
        );

        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(run.app.new_folder.is_none());

        run.click_text("∗");
        assert!(run.app.search.is_open());
        assert!(run.text_rect("Match case").is_some());
    }

    #[test]
    fn an_empty_file_says_it_has_no_headings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "just text\n").unwrap();
        let run = Run::new(dir.path(), Some(path));
        let title = run.text_rect("Outline").expect("Outline");
        let empty = run.text_rect("No headings").expect("No headings");
        assert!(title.left() > 700.0, "{title:?}");
        assert!(empty.left() > 700.0, "{empty:?}");
    }

    #[test]
    fn clicking_an_empty_heading_jumps_to_its_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "intro\n\n#\n\nbody\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let found =
            inkmark_parse::headings(&run.app.tab().doc, run.app.tab().parse().unwrap().output());
        assert_eq!(found[0].text, "");
        run.click_text("Empty heading");
        assert_eq!(
            run.app.tab().code.selection(),
            Selection::caret(found[0].offset)
        );
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(found[0].offset)
        );
    }

    #[test]
    fn outline_keeps_its_width_beside_the_sidebar() {
        assert_eq!(
            outline::column_widths(1000.0, Some(240.0), Some(200.0)),
            (240.0, 200.0)
        );
        assert_eq!(
            outline::column_widths(1000.0, None, Some(200.0)),
            (0.0, 200.0)
        );
        assert_eq!(
            outline::column_widths(400.0, Some(240.0), Some(200.0)),
            (160.0, 120.0)
        );
        assert_eq!(
            outline::column_widths(1000.0, Some(240.0), Some(360.0)),
            (240.0, 360.0)
        );
        // A wide preference still gives the panes their reserve on a narrow window.
        assert_eq!(
            outline::column_widths(400.0, Some(240.0), Some(360.0)),
            (160.0, 120.0)
        );
        assert_eq!(
            outline::column_widths(1000.0, Some(240.0), None),
            (240.0, 0.0)
        );
        assert_eq!(
            outline::column_widths(400.0, Some(240.0), None),
            (160.0, 0.0)
        );
    }

    #[test]
    fn go_to_line_moves_both_panes_and_clamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one\ntwo\nthree").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let two = text(&run.app).find("two").unwrap();
        let three = text(&run.app).find("three").unwrap();

        run.key(egui::Key::G, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!(run.text_rect("Go to line").is_some());
        run.frame(vec![egui::Event::Text("2".into())]);
        run.frame(vec![]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(two));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(two)
        );
        assert!(run.text_rect("Go to line").is_none());

        run.key(egui::Key::ArrowLeft, egui::Modifiers::ALT);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(0));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(0)
        );

        run.key(egui::Key::G, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("99".into())]);
        run.frame(vec![]);
        run.click_text("Go");
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(three));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(three)
        );
    }

    #[test]
    fn go_to_line_ignores_a_blank_entry_and_escape_closes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "one\ntwo\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.key(egui::Key::G, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("no".into())]);
        run.frame(vec![]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection().head, 0);
        assert!(run.text_rect("Go to line").is_some());
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert!(run.text_rect("Go to line").is_none());
        assert_eq!(run.app.tab().code.selection().head, 0);
        assert_eq!(text(&run.app), "one\ntwo\n");
    }

    #[test]
    fn folding_a_heading_hides_its_body_in_the_code_pane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let src = "# Alpha\nvisible body\n## Beta\ninner body\n# Gamma\ntail\n";
        fs::write(&path, src).unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        assert!(run.app.tab().code.measured_height(1) > 0.0);
        assert!(run.app.tab().live().unwrap().measured_height(1) > 0.0);

        run.click_code_mark("▾");
        let hidden = run.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(hidden.len(), 1, "{hidden:?}");
        let body = text(&run.app).find("visible body").unwrap();
        let inner = text(&run.app).find("inner body").unwrap();
        let gamma = text(&run.app).find("# Gamma").unwrap();
        assert!(hidden[0].start <= body && inner < hidden[0].end);
        assert_eq!(hidden[0].end, gamma);
        assert_eq!(run.app.tab().code.measured_height(1), 0.0);
        assert!(run.app.tab().live().unwrap().measured_height(1) > 0.0);
        assert_eq!(text(&run.app), src);

        run.app.tab().code.request_focus(&run.ctx);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("\n".into())]);
        run.frame(vec![]);
        let shifted = run.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(shifted.len(), 1, "{shifted:?}");
        assert_eq!(shifted[0].start, hidden[0].start + 1);
        assert_eq!(shifted[0].end, hidden[0].end + 1);

        let inner = text(&run.app).find("inner body").unwrap();
        let line = run.app.tab().doc.byte_to_line(inner) + 1;
        run.key(egui::Key::G, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text(line.to_string())]);
        run.frame(vec![]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(inner));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(inner)
        );
        assert!(
            run.app
                .tab()
                .code
                .hidden_ranges()
                .iter()
                .all(|range| inner < range.start || inner >= range.end),
            "{:?}",
            run.app.tab().code.hidden_ranges()
        );
        let shown = run.app.tab().doc.byte_to_line(inner);
        assert!(run.app.tab().code.measured_height(shown) > 0.0);
        assert!(run.app.tab().live().unwrap().measured_height(shown) > 0.0);

        run.click_code_mark("▾");
        assert!(!run.app.tab().code.hidden_ranges().is_empty());
        let other = dir.path().join("other.md");
        fs::write(&other, "plain\n").unwrap();
        run.app.open(other);
        run.frame(vec![]);
        assert!(run.app.tab().code.hidden_ranges().is_empty());
    }

    #[test]
    fn enter_above_a_fold_keeps_it_and_shows_the_new_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Alpha\nbody line\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.click_code_mark("▾");
        run.app.tab().code.request_focus(&run.ctx);
        run.frame(vec![]);
        run.key(egui::Key::End, egui::Modifiers::NONE);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert_eq!(text(&run.app), "# Alpha\n\nbody line\n");
        let hidden = run.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(hidden.len(), 1, "{hidden:?}");
        assert!(
            run.app.tab().code.measured_height(1) > 0.0,
            "the new line is drawn"
        );
        assert_eq!(run.app.tab().code.measured_height(2), 0.0);
        let in_code = |rect: &egui::Rect| rect.left() > 220.0 && rect.left() < 520.0;
        assert!(
            run.text_rects("▸").iter().any(in_code),
            "the heading still shows the fold"
        );
        run.click_code_mark("▸");
        assert!(run.app.tab().code.hidden_ranges().is_empty());
    }

    #[test]
    fn arrow_down_stops_on_the_last_visible_line_of_a_fold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Last\nhidden body").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.click_code_mark("▾");
        let hidden = run.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(hidden.len(), 1, "{hidden:?}");
        run.app.tab().code.request_focus(&run.ctx);
        run.frame(vec![]);
        run.key(egui::Key::ArrowDown, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection().head, 0);
        assert_eq!(run.app.tab().code.hidden_ranges(), hidden.as_slice());
        assert_eq!(run.app.tab().code.measured_height(1), 0.0);
        assert_eq!(text(&run.app), "# Last\nhidden body");
    }

    #[test]
    fn a_jump_after_a_live_edit_rebases_folds_before_revealing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Alpha\nbody line\n# Gamma\ntail\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.click_code_mark("▾");
        let start = run.app.tab().code.hidden_ranges()[0].start;
        let end = run.app.tab().code.hidden_ranges()[0].end;
        // The code pane is not on screen, so it has not shifted the fold.
        run.app.mode = Mode::Live;
        let inserted = "xxxxxxxxxxxxxxxxxxxxxxxx";
        run.app
            .tab_mut()
            .doc
            .apply(
                vec![inkmark_buffer::Edit::insert(0, inserted)],
                Selection::caret(0),
                Selection::caret(inserted.len()),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        // Inside the old fold range, outside the range once it shifts.
        run.app
            .tab_mut()
            .code
            .set_selection(Selection::caret(start));
        run.app.mode = Mode::Code;
        run.frame(vec![]);
        let hidden = run.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(hidden.len(), 1, "{hidden:?}");
        assert_eq!(hidden[0].start, start + inserted.len());
        assert_eq!(hidden[0].end, end + inserted.len());
        assert!(start < hidden[0].start);
    }

    #[test]
    fn structural_selection_runs_in_the_code_pane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let src = "one two\n\nsee [a](http://x.com) there\n";
        fs::write(&path, src).unwrap();
        let mut run = Run::new(dir.path(), Some(path));

        run.key(egui::Key::D, egui::Modifiers::COMMAND);
        let word = run.app.tab().code.selection().range();
        assert_eq!(&text(&run.app)[word.clone()], "one");
        assert_eq!(run.app.tab().live().unwrap().selection().range(), word);

        run.key(
            egui::Key::P,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::ALT),
        );
        let para = run.app.tab().code.selection().range();
        assert_eq!(&text(&run.app)[para.clone()], "one two\n");
        assert_eq!(run.app.tab().live().unwrap().selection().range(), para);

        let open = text(&run.app).find('[').unwrap();
        let close = text(&run.app).find(']').unwrap();
        run.app.tab_mut().code.set_selection(Selection::caret(open));
        run.frame(vec![]);
        run.key(
            egui::Key::Backslash,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        assert_eq!(run.app.tab().code.selection(), Selection::caret(close));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(close)
        );
        run.key(
            egui::Key::Backslash,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        assert_eq!(run.app.tab().code.selection(), Selection::caret(open));

        // The live pane swallows the chord and leaves the caret where it is.
        run.app.focus_pane(&run.ctx, Pane::Live);
        run.frame(vec![]);
        run.key(egui::Key::D, egui::Modifiers::COMMAND);
        run.key(
            egui::Key::Backslash,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        assert_eq!(text(&run.app), src);
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(open)
        );
        assert_eq!(run.app.tab().code.selection(), Selection::caret(open));
    }

    #[test]
    fn structural_selection_inside_a_fold_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let src = "# Title\n\n```\ncode\n```\n\n# Next\n";
        fs::write(&path, src).unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        run.click_code_mark("▾");
        let open = text(&run.app).find("```").unwrap();
        let close = text(&run.app).rfind("```").unwrap();
        assert!(
            run.app
                .tab()
                .code
                .hidden_ranges()
                .iter()
                .any(|range| range.start <= open && close < range.end),
            "{:?}",
            run.app.tab().code.hidden_ranges()
        );

        run.app.tab().code.request_focus(&run.ctx);
        run.app
            .tab_mut()
            .code
            .mirror_selection(Selection::caret(open));
        run.key(
            egui::Key::Backslash,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        run.frame(vec![]);
        assert_eq!(run.app.tab().code.selection(), Selection::caret(close));
        assert_eq!(
            run.app.tab().live().unwrap().selection(),
            Selection::caret(close)
        );
        assert!(
            run.app
                .tab()
                .code
                .hidden_ranges()
                .iter()
                .all(|range| close < range.start || close >= range.end),
            "{:?}",
            run.app.tab().code.hidden_ranges()
        );
        let line = run.app.tab().doc.byte_to_line(close);
        assert!(run.app.tab().code.measured_height(line) > 0.0);
        assert_eq!(text(&run.app), src);
    }

    fn hint(app: &App) -> String {
        app.hint
            .as_ref()
            .map(|(text, _)| text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn the_strip_is_hidden_until_a_second_tab_opens() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        assert_eq!(run.app.tabs.len(), 1);
        assert_eq!(run.text_rects("a.md").len(), 1, "one tab draws no strip");
        run.app.request_open(b.clone());
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert!(
            run.text_rects("a.md").len() >= 2,
            "the open file and its tab are both drawn"
        );
        assert!(run.text_rects("b.md").len() >= 2);
    }

    #[test]
    fn the_same_file_is_not_opened_twice() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "a\n").unwrap();
        let via = dir.path().join("sub/../a.md");
        let mut app = app(dir.path(), Some(path.clone()));
        app.request_open(via);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tab().doc.path(), Some(path.as_path()));
    }

    #[test]
    fn a_new_tab_is_built_with_the_current_settings() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut app = app(dir.path(), Some(a));
        app.tab_mut().code.font_size = 18.0;
        app.tab_mut().code.line_height = 30.0;
        app.tab_mut().code.show_minimap = false;
        app.tab_mut().live_mut().unwrap().font_size = 19.0;
        app.tab_mut().live_mut().unwrap().line_height = 31.0;
        app.tab_mut().live_mut().unwrap().show_minimap = false;
        app.keys.set(
            Action::Bold,
            vec![keys::Chord::parse("Ctrl+Shift+U").unwrap()],
        );
        app.install_keys();
        app.open(b);
        assert_eq!(app.tabs.len(), 2);
        let new = app.tab();
        assert_eq!(new.code.font_size, 18.0);
        assert_eq!(new.code.line_height, 30.0);
        assert!(!new.code.show_minimap);
        assert_eq!(new.live().unwrap().font_size, 19.0);
        assert_eq!(new.live().unwrap().line_height, 31.0);
        assert!(!new.live().unwrap().show_minimap);
        assert_eq!(new.code.keys(), &app.keys);
        assert_eq!(new.live().unwrap().keys(), &app.keys);
        assert_eq!(new.code.keys().shortcut_text(Action::Bold), "Ctrl+Shift+U");
        assert_eq!(
            app.tabs[0].code.keys().shortcut_text(Action::Bold),
            "Ctrl+Shift+U"
        );
        assert_ne!(app.tabs[0].code.id(), app.tabs[1].code.id());
        assert_ne!(
            app.tabs[0].live().unwrap().id(),
            app.tabs[1].live().unwrap().id()
        );
        assert_ne!(app.tabs[0].code.id(), app.tabs[0].live().unwrap().id());
        assert!(!new.preview);
    }

    #[test]
    fn switching_tabs_keeps_undo_caret_scroll_and_typed_text() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let original = "line\n".repeat(80);
        let at = 60 * "line\n".len();
        fs::write(&a, &original).unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.jump_to(at);
        for _ in 0..4 {
            run.frame(vec![]);
        }
        run.frame(vec![egui::Event::Text("A".into())]);
        for _ in 0..4 {
            run.frame(vec![]);
        }
        let caret = run.app.tab().code.selection();
        assert_eq!(caret, Selection::caret(at + 1));
        let line = run.app.tab().code.scroll_pos().line;
        assert!(line > 0, "the caret sits below the first screen");

        run.app.request_open(b.clone());
        run.settle();
        run.app.jump_to(text(&run.app).len());
        run.frame(vec![egui::Event::Text("B".into())]);
        assert_eq!(text(&run.app), "b\nB");
        assert!(run.app.tab().code.has_focus(&run.ctx));

        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        assert!(run.app.tab().code.has_focus(&run.ctx));
        assert_eq!(run.app.tab().code.selection(), caret);
        assert_eq!(run.app.tab().code.scroll_pos().line, line);
        run.frame(vec![egui::Event::Text("Z".into())]);
        let mut edited = original.clone();
        edited.insert(at, 'A');
        edited.insert(at + 1, 'Z');
        assert_eq!(text(&run.app), edited);
        assert_eq!(tab_text(&run.app, 1), "b\nB");

        run.key(egui::Key::Z, egui::Modifiers::COMMAND);
        run.key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(text(&run.app), original);
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(text(&run.app), "b\nB");
        assert!(run.app.tab().doc.can_undo());
    }

    #[test]
    fn tab_keys_follow_mru_and_the_strip_and_a_click_returns_focus() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.request_open(b.clone());
        run.app.request_open(c.clone());
        run.settle();
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));

        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.key(
            egui::Key::Tab,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));

        run.key(egui::Key::PageDown, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        run.key(egui::Key::PageDown, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.key(egui::Key::PageUp, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));

        run.key(egui::Key::Num1, egui::Modifiers::ALT);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.key(egui::Key::Num3, egui::Modifiers::ALT);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        run.key(egui::Key::Num9, egui::Modifiers::ALT);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));

        run.click_text("a.md");
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        assert!(run.app.tab().code.has_focus(&run.ctx));
        // A new tab's caret is at the start. Move it, then type there.
        run.app.jump_to(text(&run.app).len());
        run.frame(vec![egui::Event::Text("Q".into())]);
        assert_eq!(text(&run.app), "a\nQ");
        assert_eq!(tab_text(&run.app, 1), "b\n");
        assert_eq!(tab_text(&run.app, 2), "c\n");
    }

    #[test]
    fn releasing_ctrl_makes_the_landed_tab_most_recent() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.request_open(b.clone());
        run.app.request_open(c.clone());
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));

        // One press, then Ctrl up: the next press returns to the tab we left.
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        run.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
        run.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);

        // Held across two presses, the walk continues past b. Releasing
        // lands on a, and the next press returns to where that walk started.
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
        run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tab().doc.path(), Some(c.as_path()));
    }

    #[test]
    fn closing_a_dirty_tab_asks_and_the_last_tab_leaves_the_recent_list() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.request_open(b.clone());
        run.settle();
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        type_into(&mut run.app, "dirty");
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.confirm, Some(Confirm::CloseTab(run.app.tabs[1].id)));
        assert!(text(&run.app).ends_with("dirty"));
        run.click_text("Cancel");
        assert!(run.app.confirm.is_none());
        assert_eq!(run.app.tabs.len(), 2);
        assert!(run.app.after_save.is_empty());

        run.click_text_button("a.md", egui::PointerButton::Middle);
        assert_eq!(run.app.tabs.len(), 1);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert_eq!(run.app.tabs.len(), 1);
        assert_eq!(run.app.confirm, Some(Confirm::CloseTab(run.app.tabs[0].id)));
        run.click_text("Discard");
        assert!(run.app.tabs.is_empty());
        assert!(run.app.recent_list.is_none());
        assert!(!run.sent(&ViewportCommand::Close));
        run.frame(vec![]);
        assert!(run.text_rect("Recent files").is_some());
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(run.app.recent_list.is_none());
        assert!(run.app.tabs.is_empty());
        assert!(!run.sent(&ViewportCommand::Close));
        // The list is in the pane, so F1 can open the key list over it.
        run.key(egui::Key::F1, egui::Modifiers::NONE);
        assert!(run.app.show_keys);
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.show_keys);
        assert!(run.app.recent_list.is_none());
        run.frame(vec![]);
        assert!(run.text_rect("Recent files").is_some());
        run.key(egui::Key::R, egui::Modifiers::COMMAND);
        assert!(run.app.recent_list.is_none());
        run.click_text("a.md");
        assert_eq!(run.app.tabs.len(), 1);
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
    }

    #[test]
    fn closing_the_last_tab_lets_the_sidebar_open_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.request_open(b.clone());
        run.settle();
        run.app.sidebar.visible = true;
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert!(run.app.tabs.is_empty());
        assert!(run.app.recent_list.is_none());
        let start = Instant::now();
        let at = loop {
            run.frame(vec![]);
            if let Some(row) = run.app.browser.row_rect(&b) {
                break row.center();
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "sidebar listing did not arrive"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run.frame(vec![egui::Event::PointerMoved(at), press(true)]);
        run.frame(vec![press(false)]);
        assert_eq!(run.app.tabs.len(), 1);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
    }

    #[test]
    fn closing_a_clean_window_does_not_ask() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a));
        r.app.request_open(b);
        r.frame(vec![]);
        r.close_window();
        assert!(r.app.confirm.is_none());
        assert!(!r.sent(&ViewportCommand::CancelClose));
        assert!(!r.sent(&ViewportCommand::Close));
    }

    #[test]
    fn closing_a_dirty_tab_saves_that_tab_only() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "A");
        r.app.request_open(b.clone());
        type_into(&mut r.app, "B");
        r.frame(vec![]);
        r.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert_eq!(r.app.confirm, Some(Confirm::CloseTab(r.app.tabs[1].id)));
        r.click_text("Save");
        r.wait_saves();
        assert_eq!(r.app.tabs.len(), 1);
        assert_eq!(r.app.tab().doc.path(), Some(a.as_path()));
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\nB");
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");
        assert_eq!(tab_text(&r.app, 0), "a\nA");
        assert!(!r.sent(&ViewportCommand::Close));
    }

    #[test]
    fn save_all_stops_when_a_file_changed_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "A");
        r.app.request_open(b.clone());
        type_into(&mut r.app, "B");
        fs::write(&b, "theirs\n").unwrap();
        r.close_window();
        assert_eq!(r.app.confirm, Some(Confirm::CloseAll));
        r.click_text("Save all");
        r.wait_saves();
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nA");
        assert_eq!(fs::read_to_string(&b).unwrap(), "theirs\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(r.app.tab().doc.path(), Some(b.as_path()));
        assert_eq!(text(&r.app), "b\nB");
        assert!(r.app.after_save.is_empty());
        assert!(!r.sent(&ViewportCommand::Close));
        r.app.save();
        r.frame(vec![]);
        assert!(!r.sent(&ViewportCommand::Close));
        assert_eq!(fs::read_to_string(&b).unwrap(), "theirs\n");
    }

    #[test]
    fn save_as_refuses_a_path_another_tab_has_open() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut app = app(dir.path(), Some(a.clone()));
        app.request_open(b.clone());
        type_into(&mut app, "B");
        app.save_as(a.clone());
        assert!(
            app.error.as_deref().unwrap().contains("already open"),
            "{:?}",
            app.error
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");
        assert_eq!(text(&app), "b\nB");
        assert!(app.after_save.is_empty());
        // The tab's own path is still a normal save.
        app.save_as(b.clone());
        app.flush_saves();
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\nB");
        assert!(app.error.is_none());
    }

    #[test]
    fn renaming_a_folder_follows_both_open_files() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        fs::create_dir(&notes).unwrap();
        let a = notes.join("a.md");
        let b = notes.join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        type_into(&mut app, "A");
        app.request_open(b.clone());
        type_into(&mut app, "B");
        app.begin_rename(notes.clone());
        app.rename.as_mut().unwrap().name = "renamed".into();
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let renamed_a = dir.path().join("renamed/a.md");
        let renamed_b = dir.path().join("renamed/b.md");
        assert!(renamed_a.exists());
        assert!(renamed_b.exists());
        assert!(!a.exists());
        assert_eq!(app.tabs[0].doc.path(), Some(renamed_a.as_path()));
        assert_eq!(app.tabs[1].doc.path(), Some(renamed_b.as_path()));
        assert_eq!(tab_text(&app, 0), "a\nA");
        assert_eq!(tab_text(&app, 1), "b\nB");
        app.activate(0);
        app.save();
        app.activate(1);
        app.save();
        app.flush_saves();
        assert_eq!(fs::read_to_string(&renamed_a).unwrap(), "a\nA");
        assert_eq!(fs::read_to_string(&renamed_b).unwrap(), "b\nB");
    }

    #[test]
    fn a_clean_background_tab_reloads_and_a_dirty_one_is_marked() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(b.clone());
        r.settle();
        r.app.sidebar.visible = false;
        r.frame(vec![]);
        fs::write(&a, "from disk\n").unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), "from disk\n");
        assert!(r.app.tabs[0].banner.is_none());
        assert!(r.app.tabs[0].disk.is_none());
        assert_eq!(text(&r.app), "b\n");
        assert!(r.app.tab().banner.is_none());

        type_into(&mut r.app, "mine");
        r.click_tab("a.md");
        assert_eq!(r.app.tab().doc.path(), Some(a.as_path()));
        fs::write(&b, "theirs\n").unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 1), "b\nmine");
        assert!(matches!(r.app.tabs[1].disk, Some(Banner::DiskChanged)));
        assert!(r.app.tabs[1].banner.is_none());
        assert!(r.app.tab().banner.is_none());
        assert!(r.text_rect("b.md ● ↻").is_some());
        r.click_tab("b.md");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(text(&r.app), "b\nmine");
        r.app.sidebar.visible = true;
        r.frame(vec![]);
        let row = r.app.browser.row_rect(&b).expect("b.md");
        let marks = r.text_rects("↻");
        assert!(
            marks.iter().any(|mark| row.contains(mark.center())),
            "the sidebar marks the dirty file that changed on disk"
        );
    }

    #[test]
    fn a_background_reload_keeps_the_caret_and_scroll_line() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let body: String = (0..80).map(|i| format!("line {i} stays\n")).collect();
        fs::write(&a, &body).unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        let caret = r.app.tab().doc.line_to_byte(40);
        r.app.jump_to(caret);
        {
            let tab = r.app.tab_mut();
            let pos = inkmark_view::ScrollPos {
                line: 10,
                frac: 0.0,
            };
            tab.code.set_scroll_pos(pos);
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(&tab.doc, parse.output(), pos);
            }
        }
        r.app.request_open(b.clone());
        r.settle();
        let mut next = body.clone();
        next.push_str("extra from disk\n");
        fs::write(&a, &next).unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), next);
        r.click_tab("a.md");
        r.settle();
        assert_eq!(r.app.tab().code.selection().head, caret);
        assert_eq!(r.app.tab().live().unwrap().selection().head, caret);
        assert_eq!(r.app.tab().code.scroll_pos().line, 10);
        assert_eq!(
            r.app
                .tab()
                .live()
                .unwrap()
                .scroll_pos(&r.app.tab().doc, r.app.tab().parse().unwrap().output())
                .line,
            10
        );
    }

    #[test]
    fn a_deleted_background_file_keeps_its_text_until_the_tab_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(b.clone());
        r.settle();
        r.app.sidebar.visible = false;
        r.frame(vec![]);
        fs::remove_file(&a).unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), "a\n");
        assert!(matches!(r.app.tabs[0].disk, Some(Banner::DiskMissing)));
        assert!(r.app.tabs[0].banner.is_none());
        assert!(r.app.tab().banner.is_none());
        assert!(r.text_rect("a.md ✕").is_some());
        r.click_tab("a.md");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskMissing)));
        assert_eq!(text(&r.app), "a\n");
    }

    #[test]
    fn forward_reopens_a_tab_that_was_closed() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "Intro.\n\nSee [the second part](b.md#second-part).\n").unwrap();
        fs::write(&b, "# First\n\ntext\n\n## Second part\n\nend\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        let clicked_from = text(&run.app).find("Intro").unwrap() + 2;
        run.app.jump_to(clicked_from);
        run.frame(vec![]);
        run.app.follow(text(&run.app).find("second part").unwrap());
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        let in_b = run.app.selection().head;
        run.key(egui::Key::ArrowLeft, egui::Modifiers::ALT);
        run.settle();
        assert_eq!(run.app.tab().doc.path(), Some(a.as_path()));
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        run.click_text_button("b.md", egui::PointerButton::Middle);
        assert_eq!(run.app.tabs.len(), 1);
        run.key(egui::Key::ArrowRight, egui::Modifiers::ALT);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(b.as_path()));
        assert_eq!(run.app.selection().head, in_b);
    }

    #[test]
    fn every_open_dirty_file_is_marked_in_the_sidebar() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut run.app, "a");
        run.app.request_open(b.clone());
        type_into(&mut run.app, "b");
        run.frame(vec![]);
        let a_row = run.app.browser.row_rect(&a).expect("a.md");
        let b_row = run.app.browser.row_rect(&b).expect("b.md");
        let marks = run.text_rects("●");
        assert!(
            marks.iter().any(|mark| a_row.contains(mark.center())),
            "a.md is dirty and not the file on screen"
        );
        assert!(
            marks.iter().any(|mark| b_row.contains(mark.center())),
            "b.md is dirty"
        );
    }

    #[test]
    fn the_close_prompt_stays_on_the_dirty_tab() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        type_into(&mut r.app, "unsaved");
        r.app.request_open(b.clone());
        r.frame(vec![]);
        let dirty = r.app.tabs[0].id;
        r.close_window();
        assert_eq!(r.app.confirm, Some(Confirm::Close(dirty)));
        assert_eq!(r.app.tab().doc.path(), Some(a.as_path()));
        r.frame(vec![]);
        assert!(r.text_rect("a.md has unsaved changes.").is_some());
        r.key(egui::Key::Tab, egui::Modifiers::COMMAND);
        assert_eq!(
            r.app.tab().doc.path(),
            Some(a.as_path()),
            "Ctrl+Tab does not switch under the prompt"
        );
        assert_eq!(r.app.confirm, Some(Confirm::Close(dirty)));
        r.click_text("Save");
        r.wait_saves();
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nunsaved");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\n");
        assert!(r.sent(&ViewportCommand::Close));
    }

    #[test]
    fn save_as_writes_the_tab_that_opened_the_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        type_into(&mut app, "A");
        app.request_open(b.clone());
        type_into(&mut app, "B");
        let id = app.tab().id;
        let (hook, kinds) = mpsc::channel();
        app.dialog_hook = Some(hook);
        app.spawn_dialog(DialogKind::SaveAs(id));
        assert_eq!(kinds.try_recv().unwrap(), DialogKind::SaveAs(id));
        app.activate(0);
        assert_eq!(app.tab().doc.path(), Some(a.as_path()));
        let dest = dir.path().join("out.md");
        let (tx, rx) = mpsc::channel();
        app.dialog = Some(rx);
        tx.send(DialogResult::SaveAs(id, Some(dest.clone())))
            .unwrap();
        app.poll_dialog(&ctx);
        app.flush_saves();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "b\nB");
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");
        assert_eq!(tab_text(&app, 0), "a\nA");
        let saved = app.tabs.iter().find(|tab| tab.id == id).unwrap();
        assert_eq!(saved.doc.path(), Some(dest.as_path()));
        assert!(!saved.doc.is_dirty());

        let gone = dir.path().join("gone.md");
        let (tx, rx) = mpsc::channel();
        app.dialog = Some(rx);
        tx.send(DialogResult::SaveAs(999, Some(gone.clone())))
            .unwrap();
        app.poll_dialog(&ctx);
        assert!(!gone.exists());
        assert!(app.after_save.is_empty());
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\n");
    }

    #[test]
    fn save_as_refuses_another_spelling_of_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let via = dir.path().join("sub/../draft.md");
        let direct = dir.path().join("draft.md");
        let nested = dir.path().join("sub/missing/../../draft.md");
        assert!(same_file(&via, &direct));
        assert!(same_file(&nested, &direct));
        assert!(!same_file(&dir.path().join("sub/draft.md"), &direct));

        let other = dir.path().join("other.md");
        fs::write(&other, "other\n").unwrap();
        let mut app = app(dir.path(), Some(via.clone()));
        assert!(!direct.exists());
        app.request_open(other);
        type_into(&mut app, "x");
        app.save_as(direct.clone());
        assert!(
            app.error.as_deref().unwrap().contains("already open"),
            "{:?}",
            app.error
        );
        assert!(!direct.exists());
        assert_eq!(tab_text(&app, 1), "other\nx");
        assert_eq!(app.tabs[0].doc.path(), Some(via.as_path()));
    }

    #[test]
    fn a_missing_background_file_is_not_reloaded_when_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(b.clone());
        r.settle();
        fs::remove_file(&a).unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), "a\n");
        assert!(matches!(r.app.tabs[0].disk, Some(Banner::DiskMissing)));
        fs::write(&a, "replaced\n").unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), "a\n");
        assert!(matches!(r.app.tabs[0].disk, Some(Banner::DiskChanged)));
        assert!(r.app.tabs[0].banner.is_none());
        r.click_tab("a.md");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(text(&r.app), "a\n");
    }

    #[test]
    fn a_reloaded_fold_is_kept_only_when_it_is_still_a_heading() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let src = "# One\nbody one\n# Two\nbody two\n";
        fs::write(&a, src).unwrap();
        fs::write(&b, "b\n").unwrap();
        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.click_code_mark("▾");
        r.click_code_mark("▾");
        let before = r.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(before.len(), 2, "{before:?}");
        r.app.request_open(b.clone());
        r.settle();
        let replaced = "plain\nbody one\n# Two\nbody two\n";
        assert_eq!(replaced.len(), src.len());
        fs::write(&a, replaced).unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), replaced);
        assert!(
            r.app.tabs[0].code.hidden_ranges().is_empty(),
            "the body stays visible until the new parse settles"
        );
        r.click_tab("a.md");
        r.settle();
        let after = r.app.tab().code.hidden_ranges().to_vec();
        assert_eq!(after.len(), 1, "{after:?}");
        assert_eq!(after[0], before[1]);
    }

    #[test]
    fn the_empty_list_scrolls_the_selected_row_into_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..10 {
            let path = dir.path().join(format!("n{i:02}.md"));
            fs::write(&path, "x\n").unwrap();
            paths.push(path);
        }
        let mut run = Run::new(dir.path(), Some(paths[0].clone()));
        for path in paths.iter().skip(1) {
            run.app.request_open(path.clone());
        }
        run.settle();
        run.app.sidebar.visible = false;
        while !run.app.tabs.is_empty() {
            run.key(egui::Key::W, egui::Modifiers::COMMAND);
        }
        assert!(run.app.tabs.is_empty());
        run.ctx
            .memory_mut(|m| m.surrender_focus(egui::Id::unique("file_browser")));
        let size = egui::vec2(1000.0, 200.0);
        run.frame_sized(vec![], size);
        assert_eq!(run.app.empty_recent, 0);
        for _ in 0..9 {
            run.frame_sized(
                vec![shortcut(egui::Key::ArrowDown, egui::Modifiers::NONE)],
                size,
            );
        }
        run.frame_sized(vec![], size);
        assert_eq!(run.app.empty_recent, 9);
        assert!(
            run.text_in_view("n00.md"),
            "Down leaves the selected row on screen"
        );
        assert!(
            !run.text_in_view("n09.md"),
            "the first row scrolls off a short window"
        );
    }

    fn write_session(dir: &Path, active: usize, tabs: Vec<session_tabs::StoredTab>) {
        session_tabs::save(&dir.join("tabs"), &session_tabs::Session { active, tabs }).unwrap();
    }

    fn stored(
        path: &Path,
        preview: bool,
        caret: usize,
        line: usize,
        frac: f32,
    ) -> session_tabs::StoredTab {
        session_tabs::StoredTab {
            path: path.to_path_buf(),
            preview,
            caret,
            scroll_line: line,
            scroll_frac: frac,
        }
    }

    #[test]
    fn reopening_restores_tabs_the_caret_and_the_scroll() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "one\ntwo\nthree\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::with_recent(
            &ctx,
            Some(a.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        app.open_tab(b.clone(), false);
        app.activate(0);
        let caret = app.tab().doc.line_to_byte(2);
        app.jump_to(caret);
        let scroll = ScrollPos { line: 1, frac: 0.5 };
        {
            let tab = app.tab_mut();
            tab.code.set_scroll_pos(scroll);
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(&tab.doc, parse.output(), scroll);
            }
        }
        app.remember_session();

        let ctx = egui::Context::default();
        let app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert_eq!(app.tabs.len(), 2);
        assert!(same_file(app.tabs[0].doc.path().unwrap(), &a));
        assert!(same_file(app.tabs[1].doc.path().unwrap(), &b));
        assert!(same_file(app.tab().doc.path().unwrap(), &a));
        assert!(!app.tabs[0].preview);
        assert!(app.tabs[1].preview);
        assert_eq!(app.tab().code.selection().head, caret);
        assert_eq!(app.tab().live().unwrap().selection().head, caret);
        assert_eq!(app.tab().code.scroll_pos().line, 1);
        assert!((app.tab().code.scroll_pos().frac - 0.5).abs() < 0.001);
        assert_eq!(
            app.tab()
                .live()
                .unwrap()
                .scroll_pos(&app.tab().doc, app.tab().parse().unwrap().output())
                .line,
            1
        );
        assert!(app.error.is_none());
        assert!(app.recent_list.is_none());
    }

    #[test]
    fn a_missing_tab_is_skipped_and_a_bad_session_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let gone = dir.path().join("gone.md");
        fs::write(&a, "keep\n").unwrap();
        write_session(
            dir.path(),
            1,
            vec![stored(&a, false, 2, 0, 0.0), stored(&gone, true, 0, 0, 0.0)],
        );
        let ctx = egui::Context::default();
        let app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert_eq!(app.tabs.len(), 1);
        assert!(same_file(app.tab().doc.path().unwrap(), &a));
        assert_eq!(app.tab().code.selection().head, 2);
        assert!(!app.tab().preview);
        assert!(app.error.is_none());
        assert!(!gone.exists());

        let bad = dir.path().join("bad-state");
        fs::create_dir(&bad).unwrap();
        let store = bad.join("tabs");
        fs::write(&store, "nope\n").unwrap();
        let ignored = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(bad.join("recent"))),
        );
        assert!(ignored.tab().doc.path().is_none());
        assert!(ignored.error.is_none());
        assert_eq!(fs::read_to_string(&store).unwrap(), "nope\n");
    }

    #[test]
    fn a_live_only_session_stays_live_only() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "alpha\n").unwrap();
        write_session(dir.path(), 0, vec![stored(&a, false, 0, 0, 0.0)]);
        let layout = dir.path().join("layout");
        fs::write(&layout, "live\n1\n1\n0.5\n200\n1\n").unwrap();
        let before = fs::read_to_string(&layout).unwrap();
        let ctx = egui::Context::default();
        let app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(app.mode == Mode::Live);
        assert!(app.tab().focus == Pane::Live);
        assert!(same_file(app.tab().doc.path().unwrap(), &a));
        assert_eq!(fs::read_to_string(&layout).unwrap(), before);
    }

    #[test]
    fn an_unreadable_tab_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.md");
        let good = dir.path().join("good.md");
        fs::write(&bad, [0xff]).unwrap();
        fs::write(&good, "keep\n").unwrap();
        write_session(
            dir.path(),
            0,
            vec![
                stored(&bad, false, 4, 1, 0.0),
                stored(&good, false, 2, 0, 0.0),
            ],
        );
        let ctx = egui::Context::default();
        let app = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert_eq!(app.tabs.len(), 1);
        assert!(same_file(app.tab().doc.path().unwrap(), &good));
        let error = app.error.expect("the unreadable file is reported");
        assert!(error.contains("bad.md"), "{error}");
        assert!(error.contains("UTF-8"), "{error}");
        let kept = session_tabs::load(&dir.path().join("tabs")).unwrap();
        assert!(
            kept.tabs.iter().any(|tab| same_file(&tab.path, &bad)),
            "the session dropped the unreadable file"
        );
        assert_eq!(
            kept.tabs
                .iter()
                .find(|tab| same_file(&tab.path, &bad))
                .unwrap()
                .caret,
            4
        );

        fs::write(&bad, "fixed\n").unwrap();
        let again = App::with_recent(
            &ctx,
            None,
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(again.error.is_none(), "{:?}", again.error);
        assert_eq!(again.tabs.len(), 2);
        assert!(
            again
                .tabs
                .iter()
                .any(|tab| tab.doc.path().is_some_and(|p| same_file(p, &bad)))
        );
        assert!(
            again
                .tabs
                .iter()
                .any(|tab| tab.doc.path().is_some_and(|p| same_file(p, &good)))
        );
        let fixed = again
            .tabs
            .iter()
            .find(|tab| tab.doc.path().is_some_and(|p| same_file(p, &bad)))
            .unwrap();
        assert_eq!(fixed.code.selection().head, 4);
    }

    #[test]
    fn a_file_argument_opens_beside_the_restored_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        fs::write(&c, "gamma\n").unwrap();
        write_session(
            dir.path(),
            0,
            vec![stored(&a, false, 3, 0, 0.0), stored(&b, false, 1, 0, 0.0)],
        );
        let ctx = egui::Context::default();
        let recent = recent::Recent::from_store(Some(dir.path().join("recent")));
        let opened = App::with_recent(&ctx, Some(c.clone()), recent);
        assert_eq!(opened.tabs.len(), 3);
        assert!(same_file(opened.tabs[0].doc.path().unwrap(), &a));
        assert!(same_file(opened.tabs[1].doc.path().unwrap(), &b));
        assert!(same_file(opened.tab().doc.path().unwrap(), &c));
        assert_eq!(opened.tabs[0].code.selection().head, 3);

        // The launch above saved the three open tabs. Put the two-tab
        // session back, so this launch is the one that already has the file.
        write_session(
            dir.path(),
            0,
            vec![stored(&a, false, 3, 0, 0.0), stored(&b, false, 1, 0, 0.0)],
        );
        let again = recent::Recent::from_store(Some(dir.path().join("recent")));
        let focused = App::with_recent(&ctx, Some(a.clone()), again);
        assert_eq!(focused.tabs.len(), 2);
        assert!(same_file(focused.tab().doc.path().unwrap(), &a));
        assert_eq!(focused.tabs[0].code.selection().head, 3);
    }

    #[test]
    fn a_folder_argument_does_not_restore_or_clear_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        fs::create_dir(&notes).unwrap();
        let a = dir.path().join("a.md");
        fs::write(&a, "alpha\n").unwrap();
        write_session(dir.path(), 0, vec![stored(&a, false, 1, 0, 0.0)]);
        let before = fs::read_to_string(dir.path().join("tabs")).unwrap();
        let ctx = egui::Context::default();
        let app = App::with_recent(
            &ctx,
            Some(notes.clone()),
            recent::Recent::from_store(Some(dir.path().join("recent"))),
        );
        assert!(app.tab().doc.path().is_none());
        assert_eq!(app.browser.root(), notes);
        assert_eq!(fs::read_to_string(dir.path().join("tabs")).unwrap(), before);
    }

    #[test]
    fn ctrl_shift_t_reopens_the_most_recently_closed_tab() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\nline\n").unwrap();
        fs::write(&c, "gamma\nline\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.request_open(b.clone());
        run.app.request_open(c.clone());
        let c_at = run.app.tab().doc.line_to_byte(1);
        run.app.jump_to(c_at);
        {
            let tab = run.app.tab_mut();
            let pos = ScrollPos {
                line: 1,
                frac: 0.25,
            };
            tab.code.set_scroll_pos(pos);
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(&tab.doc, parse.output(), pos);
            }
        }
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &b));
        let b_at = 2;
        run.app.jump_to(b_at);
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &a));

        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::T, shift);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &b));
        assert_eq!(run.app.tab().code.selection().head, b_at);
        assert!(!run.app.tab().preview);
        run.key(egui::Key::T, shift);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &c));
        assert_eq!(run.app.tab().code.selection().head, c_at);
        assert_eq!(run.app.tab().code.scroll_pos().line, 1);
        assert_eq!(run.app.tabs.len(), 3);

        while !run.app.tabs.is_empty() {
            run.key(egui::Key::W, egui::Modifiers::COMMAND);
        }
        run.key(egui::Key::T, shift);
        assert_eq!(run.app.tabs.len(), 1);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &a));
    }

    #[test]
    fn ctrl_shift_t_skips_a_deleted_file_and_keeps_ten() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.app.request_open(b.clone());
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        fs::remove_file(&b).unwrap();
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::T, shift);
        assert_eq!(run.app.tabs.len(), 1);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &a));
        assert!(!b.exists());

        let mut paths = Vec::new();
        for i in 0..11 {
            let path = dir.path().join(format!("n{i}.md"));
            fs::write(&path, format!("{i}\n")).unwrap();
            run.app.request_open(path.clone());
            paths.push(path);
        }
        while !run.app.tabs.is_empty() {
            run.key(egui::Key::W, egui::Modifiers::COMMAND);
        }
        // Ctrl+W closes the tab on screen and lands on the previous one, so
        // the files close from n10 down through n0 and then a. The stack
        // keeps the last ten of those. n9 and n10 were closed first.
        let mut expect = vec![a];
        expect.extend(paths.iter().take(9).cloned());
        for path in &expect {
            run.key(egui::Key::T, shift);
            let got = run.app.tab().doc.path().unwrap();
            assert!(
                same_file(got, path),
                "reopened {} wanted {}",
                got.display(),
                path.display()
            );
        }
        let open = run.app.tabs.len();
        assert_eq!(open, expect.len());
        run.key(egui::Key::T, shift);
        assert_eq!(run.app.tabs.len(), open);
    }

    #[test]
    fn fuzzed_tab_switches_keep_each_documents_keystrokes() {
        let iters: usize = std::env::var("FUZZ_ITERS")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(40);
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "").unwrap();
        fs::write(&b, "").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.request_open(b);
        run.settle();
        run.app.sidebar.visible = false;
        run.frame(vec![]);
        let mut expected = [String::new(), String::new()];
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..iters {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            match state % 7 {
                0 => {
                    let before = run.app.active;
                    run.key(egui::Key::Tab, egui::Modifiers::COMMAND);
                    assert_ne!(run.app.active, before);
                }
                1 => {
                    let before = run.app.active;
                    run.key(
                        egui::Key::Tab,
                        egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    );
                    assert_ne!(run.app.active, before);
                }
                2 | 3 => {
                    let name = if run.app.active == 0 { "b.md" } else { "a.md" };
                    run.click_tab(name);
                    let want = usize::from(name == "b.md");
                    assert_eq!(run.app.active, want, "click on {name}");
                    assert!(run.app.tab().code.has_focus(&run.ctx));
                }
                _ => {
                    let ch = (b'a' + (state % 26) as u8) as char;
                    run.frame(vec![egui::Event::Text(ch.to_string())]);
                    expected[run.app.active].push(ch);
                }
            }
        }
        assert_eq!(tab_text(&run.app, 0), expected[0]);
        assert_eq!(tab_text(&run.app, 1), expected[1]);
    }

    #[test]
    fn a_background_tab_keeps_its_line_cache_until_the_budget_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "# A\n\nAlpha paragraph.\n").unwrap();
        fs::write(&b, "# B\n\nBeta paragraph.\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a.clone()));
        run.frame(vec![]);
        run.app.open_tab(b.clone(), true);
        run.frame(vec![]);
        assert!(run.app.tabs[1].code.cached_line_bytes() > 0);
        run.app.trim_background_line_caches_over(0);
        assert_eq!(run.app.tabs[0].code.cached_line_bytes(), 0);
        assert_eq!(run.app.tabs[0].live().unwrap().cached_line_bytes(), 0);
        assert!(run.app.tabs[1].code.cached_line_bytes() > 0);
        // Under the real budget the background cache stays, so a switch
        // paints lines that were already shaped.
        run.app.open_tab(a, true);
        run.frame(vec![]);
        let kept = run.app.tabs[1].code.cached_line_bytes();
        run.app.trim_background_line_caches();
        assert_eq!(run.app.tabs[1].code.cached_line_bytes(), kept);
    }

    #[test]
    fn a_background_parse_does_not_ask_for_an_immediate_frame() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "beta\n").unwrap();
        let mut run = Run::new(dir.path(), Some(a));
        run.app.open_tab(b, true);
        run.settle();
        run.frame(vec![]);
        let delay = run
            .out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|viewport| viewport.repaint_delay)
            .unwrap_or(std::time::Duration::MAX);
        assert!(
            delay > std::time::Duration::from_millis(100),
            "a background tab asked for a frame now ({delay:?})"
        );
    }

    #[test]
    fn switching_tabs_with_matching_parse_revision_refreshes_outline_and_clamps_jumps() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed.md");
        let long = dir.path().join("long.md");
        let short = dir.path().join("short.md");
        fs::write(&seed, "# Seed\n").unwrap();
        fs::write(&long, "# Long\n\nBody paragraph.\n\n## Deep heading\n").unwrap();
        fs::write(&short, "# Short\n").unwrap();

        let mut run = Run::new(dir.path(), Some(seed));
        run.app.open_tab(long, true);
        run.settle();
        run.frame(vec![]);
        let long_rev = run.app.tab().parse().unwrap().revision();
        assert_eq!(run.app.outline.rows().len(), 2);

        run.app.open_tab(short, true);
        run.settle();
        run.frame(vec![]);
        assert_eq!(run.app.tab().parse().unwrap().revision(), long_rev);
        assert_eq!(run.app.outline.rows().len(), 1);
        assert_eq!(run.app.outline.rows()[0].text, "Short");

        // Jumping past EOF must clamp without panicking on status_ui.
        run.app.jump_to(999);
        assert_eq!(
            run.app.selection(),
            Selection::caret(run.app.tab().doc.len())
        );
        run.frame(vec![]);
    }

    #[test]
    fn travel_and_pending_jump_clamp_mid_utf8_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utf8.md");
        fs::write(&path, "aé\n").unwrap();

        let mut run = Run::new(dir.path(), Some(path.clone()));
        run.settle();
        // Byte 2 sits in the middle of 'é' (1..3); clamping must land at byte 1
        // (start of 'é'), not byte 0 (previous character).
        assert!(!run.app.tab().doc.is_char_boundary(2));

        // Direct travel in the active tab must clamp to a valid char boundary.
        run.app.travel(Travel::Back(Place {
            path: Some(path.clone()),
            offset: 2,
        }));
        let head = run.app.selection().head;
        assert!(run.app.tab().doc.is_char_boundary(head));
        assert_eq!(head, 1);
        run.frame(vec![]);

        // Pending Jump::Offset after settling must also clamp to a valid char boundary.
        let tab_id = run.app.tab().id;
        run.app.pending_jump = Some(PendingJump {
            tab: tab_id,
            path,
            jump: Jump::Offset(2),
        });
        run.app.apply_pending_jump();
        let head = run.app.selection().head;
        assert!(run.app.tab().doc.is_char_boundary(head));
        assert_eq!(head, 1);
        run.frame(vec![]);
    }

    #[test]
    fn save_all_on_window_close_prompts_second_untitled_tab_and_disconnect_clears_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = app(dir.path(), None);
        type_into(&mut app, "first\n");
        let first_id = app.tab().id;
        app.push_tab(Document::default());
        type_into(&mut app, "second\n");
        let second_id = app.tab().id;
        assert_ne!(first_id, second_id);

        let (hook, kinds) = mpsc::channel();
        app.dialog_hook = Some(hook);
        app.after_save.defer_window();

        // Saving the first untitled tab through poll_dialog must clear self.dialog
        // before finish_save_as runs, so SaveAs for the second untitled tab is spawned.
        let first_path = dir.path().join("first.md");
        let (tx1, rx1) = mpsc::channel();
        app.dialog = Some(rx1);
        tx1.send(DialogResult::SaveAs(first_id, Some(first_path.clone())))
            .unwrap();
        app.poll_dialog(&ctx);
        app.flush_saves();
        assert_eq!(fs::read_to_string(&first_path).unwrap(), "first\n");
        assert_eq!(kinds.try_recv().unwrap(), DialogKind::SaveAs(second_id));
        assert!(app.dialog.is_none());
        assert!(app.after_save.window);

        // An empty channel keeps the dialog and after_save intact.
        let (tx2, rx2) = mpsc::channel::<DialogResult>();
        app.dialog = Some(rx2);
        app.poll_dialog(&ctx);
        assert!(app.dialog.is_some());
        assert!(app.after_save.window);

        // A disconnected dialog channel clears both dialog and after_save.
        drop(tx2);
        app.poll_dialog(&ctx);
        assert!(app.dialog.is_none());
        assert!(app.after_save.is_empty());
        assert!(app.error.is_some());

        // Attempting Save on an untitled tab while another dialog is open must
        // clear after_save and surface a hint rather than leaving close armed.
        let (_tx3, rx3) = mpsc::channel::<DialogResult>();
        app.dialog = Some(rx3);
        app.after_save.defer_window();
        app.hint = None;
        app.save();
        assert!(app.after_save.is_empty());
        assert!(app.hint.is_some());
        assert!(kinds.try_recv().is_err());
    }

    #[test]
    fn following_relative_link_with_anchor_to_already_open_tab_jumps_and_records_history() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let other = dir.path().join("other.md");
        let index = sub.join("index.md");
        fs::write(&other, "# Top\n\nintro\n\n## Setup\n\nsteps\n").unwrap();
        fs::write(&index, "Start.\n\nSee [setup](../other.md#setup).\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(other.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.open_tab(index.clone(), true);
        settle(&ctx, &mut app, &mut time);

        let clicked_from = offset_of(&app, "Start") + 2;
        app.jump_to(clicked_from);
        drive(&ctx, &mut app, &mut time, vec![]);

        app.follow(offset_of(&app, "setup"));
        settle(&ctx, &mut app, &mut time);

        assert_eq!(app.tabs.len(), 2, "must reuse the already-open tab");
        assert!(same_file(app.tab().doc.path().unwrap(), &other));
        assert_eq!(
            app.selection().head,
            offset_of(&app, "Setup"),
            "anchor jump must not be dropped for a non-canonical path"
        );
        assert_eq!(app.back.len(), 1, "history must be committed");
        assert!(same_file(app.back[0].path.as_deref().unwrap(), &index));

        app.go_back();
        settle(&ctx, &mut app, &mut time);
        assert!(same_file(app.tab().doc.path().unwrap(), &index));
        assert_eq!(app.selection().head, clicked_from);
        assert!(app.back.is_empty());
        assert_eq!(app.forward.len(), 1);
    }

    #[test]
    fn travel_and_search_hit_match_non_canonical_open_tab_paths() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        fs::write(&a, "alpha target omega\n").unwrap();
        fs::write(&b, "beta\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(a.clone()));
        let mut time = 0.0;
        settle(&ctx, &mut app, &mut time);
        app.open_tab(b.clone(), true);
        settle(&ctx, &mut app, &mut time);

        // Travel back using a non-canonical path spelling of the already-open a.md tab.
        let non_canon_a = sub.join("../a.md");
        app.back.push(Place {
            path: Some(non_canon_a.clone()),
            offset: 6,
        });
        app.go_back();
        settle(&ctx, &mut app, &mut time);

        assert!(same_file(app.tab().doc.path().unwrap(), &a));
        assert_eq!(app.selection().head, 6);
        assert!(
            app.back.is_empty(),
            "travel must not unwind back stack when open landed on the same file"
        );
        assert_eq!(app.forward.len(), 1);
        assert!(same_file(app.forward[0].path.as_deref().unwrap(), &b));

        // Travel within the active tab via a non-canonical path spelling.
        app.back.push(Place {
            path: Some(non_canon_a.clone()),
            offset: 13,
        });
        app.go_back();
        assert_eq!(app.selection().head, 13);
        assert!(app.back.is_empty());
        assert_eq!(app.forward.len(), 2);

        // Search hit targeting the active tab via a non-canonical path selects and records history.
        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::F, shift)],
        );
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![egui::Event::Text("target".into())],
        );
        let before_back = app.back.len();
        app.open_search_hit(SearchChoice {
            open: SearchOpen::Match {
                path: non_canon_a,
                range: 6..12,
                text: "target".into(),
            },
            pin: true,
        });
        assert_eq!(
            app.selection(),
            Selection {
                anchor: 6,
                head: 12,
            }
        );
        assert_eq!(app.back.len(), before_back + 1);
    }

    #[test]
    fn rename_move_and_trash_follow_tabs_opened_via_relative_or_symlink_paths() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let sub = real.join("sub");
        let archive = dir.path().join("archive");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir(&archive).unwrap();

        let file_a = real.join("a.md");
        let file_b = real.join("b.md");
        fs::write(&file_a, "alpha\n").unwrap();
        fs::write(&file_b, "beta\n").unwrap();

        let rel_a = sub.join("../a.md");
        #[cfg(unix)]
        let (tab_b_path, link_dir) = {
            let link_dir = dir.path().join("link_dir");
            let link_b = dir.path().join("link_b.md");
            std::os::unix::fs::symlink(&real, &link_dir).unwrap();
            std::os::unix::fs::symlink(&file_b, &link_b).unwrap();
            (link_b, Some(link_dir))
        };
        #[cfg(not(unix))]
        let (tab_b_path, link_dir): (PathBuf, Option<PathBuf>) = (sub.join("../b.md"), None);

        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(rel_a));
        app.open_tab(tab_b_path, true);
        app.trash = Box::new(FolderTrash(bin.path().to_path_buf()));

        // Rename real/a.md from the sidebar: tab 0 opened via real/sub/../a.md must follow.
        app.begin_rename(file_a.clone());
        app.rename.as_mut().unwrap().name = "renamed.md".into();
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let renamed_a = real.join("renamed.md");
        assert!(renamed_a.exists());
        assert_eq!(app.tabs[0].doc.path(), Some(renamed_a.as_path()));

        // Trash real/b.md from the sidebar: tab 1 opened via symlink/relative path must be marked missing.
        app.trash_confirm = Some(file_b.clone());
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(!file_b.exists());
        assert!(
            matches!(app.tabs[1].banner, Some(Banner::DiskMissing)),
            "trashing the target must mark a tab opened via symlink/relative path missing"
        );
        assert!(matches!(app.tabs[1].disk, Some(Banner::DiskMissing)));

        // Move folder `real` into `archive` while a tab is open via symlinked directory.
        let folder_tab_path = link_dir
            .as_ref()
            .map(|d| d.join("renamed.md"))
            .unwrap_or_else(|| sub.join("../renamed.md"));
        app.tabs[0].doc.set_path(&folder_tab_path);
        app.move_entry(real.clone(), archive.clone());
        let moved_a = archive.join("real/renamed.md");
        assert!(moved_a.exists());
        assert_eq!(app.tabs[0].doc.path(), Some(moved_a.as_path()));
    }

    #[cfg(unix)]
    #[test]
    fn moving_a_relative_symlink_does_not_retarget_the_real_file_tab() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        fs::create_dir(&archive).unwrap();

        let real = dir.path().join("real.md");
        let link = dir.path().join("link.md");
        fs::write(&real, "hello\n").unwrap();
        std::os::unix::fs::symlink("real.md", &link).unwrap();

        let mut app_real = app(dir.path(), Some(real.clone()));
        app_real.move_entry(link.clone(), archive.clone());

        let moved_link = archive.join("link.md");
        assert!(real.exists());
        assert!(fs::symlink_metadata(&moved_link).is_ok());
        assert_eq!(
            app_real.tabs[0].doc.path(),
            Some(real.as_path()),
            "moving a symlink must not retarget a tab opened on the real file"
        );

        // Moving a symlink must still retarget a tab opened through that symlink.
        let link2 = dir.path().join("link2.md");
        std::os::unix::fs::symlink("real.md", &link2).unwrap();
        let mut app_link = app(dir.path(), Some(dir.path().to_path_buf()));
        app_link.open_tab(link2.clone(), true);
        app_link.move_entry(link2.clone(), archive.clone());
        let moved_link2 = archive.join("link2.md");
        assert_eq!(
            app_link.tabs[0].doc.path(),
            Some(moved_link2.as_path()),
            "moving a symlink must retarget a tab opened through that symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn renaming_a_symlink_does_not_rename_the_real_file_tab() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.md");
        let link = dir.path().join("link.md");
        fs::write(&real, "hello\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let ctx = egui::Context::default();
        let mut app_real = app(dir.path(), Some(real.clone()));

        app_real.begin_rename(link.clone());
        app_real.rename.as_mut().unwrap().name = "renamed_link.md".into();
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app_real,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );

        let renamed_link = dir.path().join("renamed_link.md");
        assert!(real.exists());
        assert!(fs::symlink_metadata(&renamed_link).is_ok());
        assert_eq!(
            app_real.tabs[0].doc.path(),
            Some(real.as_path()),
            "renaming a symlink must not retarget a tab opened on the real file"
        );

        // Renaming a symlink must still retarget a tab opened through that symlink.
        let mut app_link = app(dir.path(), Some(dir.path().to_path_buf()));
        app_link.open_tab(renamed_link.clone(), true);
        app_link.begin_rename(renamed_link.clone());
        app_link.rename.as_mut().unwrap().name = "renamed_link2.md".into();
        drive(
            &ctx,
            &mut app_link,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let renamed_link2 = dir.path().join("renamed_link2.md");
        assert_eq!(
            app_link.tabs[0].doc.path(),
            Some(renamed_link2.as_path()),
            "renaming a symlink must retarget a tab opened through that symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn trashing_a_symlink_does_not_mark_the_real_file_tab_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.md");
        let link = dir.path().join("link.md");
        fs::write(&real, "hello\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let ctx = egui::Context::default();
        let mut app_real = app(dir.path(), Some(real.clone()));
        app_real.trash = Box::new(FolderTrash(bin.path().to_path_buf()));

        app_real.trash_confirm = Some(link.clone());
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app_real,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );

        assert!(real.exists());
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(
            !matches!(app_real.tabs[0].banner, Some(Banner::DiskMissing)),
            "trashing a symlink must not mark a tab opened on the real file missing"
        );
        assert!(!matches!(app_real.tabs[0].disk, Some(Banner::DiskMissing)));

        // Trashing a symlink must still mark a tab opened through that symlink missing.
        let link2 = dir.path().join("link2.md");
        std::os::unix::fs::symlink(&real, &link2).unwrap();
        let mut app_link = app(dir.path(), Some(dir.path().to_path_buf()));
        app_link.open_tab(link2.clone(), true);
        app_link.trash = Box::new(FolderTrash(bin.path().to_path_buf()));
        app_link.trash_confirm = Some(link2.clone());
        drive(
            &ctx,
            &mut app_link,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(
            matches!(app_link.tabs[0].banner, Some(Banner::DiskMissing)),
            "trashing a symlink must mark a tab opened through that symlink missing"
        );
        assert!(matches!(app_link.tabs[0].disk, Some(Banner::DiskMissing)));
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlink_move_and_trash_only_affect_tabs_opened_through_the_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real_dir");
        let archive = dir.path().join("archive");
        fs::create_dir(&real_dir).unwrap();
        fs::create_dir(&archive).unwrap();

        let real_a = real_dir.join("a.md");
        let real_b = real_dir.join("b.md");
        fs::write(&real_a, "alpha\n").unwrap();
        fs::write(&real_b, "beta\n").unwrap();
        let link_dir = dir.path().join("link_dir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let link_b = link_dir.join("b.md");

        let ctx = egui::Context::default();
        let mut app = app(dir.path(), Some(real_a.clone()));
        app.open_tab(link_b.clone(), true);
        app.trash = Box::new(FolderTrash(bin.path().to_path_buf()));

        app.back.push(Place {
            path: Some(real_a.clone()),
            offset: 1,
        });
        app.back.push(Place {
            path: Some(link_b.clone()),
            offset: 2,
        });

        app.move_entry(link_dir.clone(), archive.clone());

        let moved_link_dir = archive.join("link_dir");
        let moved_link_b = moved_link_dir.join("b.md");
        assert_eq!(
            app.tabs[0].doc.path(),
            Some(real_a.as_path()),
            "moving a directory symlink must leave a tab on real_dir/a.md untouched"
        );
        assert_eq!(
            app.tabs[1].doc.path(),
            Some(moved_link_b.as_path()),
            "moving a directory symlink must retarget a tab opened through link_dir/b.md"
        );
        assert_eq!(
            app.back[0].path.as_deref(),
            Some(real_a.as_path()),
            "moving a directory symlink must leave history on real_dir/a.md untouched"
        );
        assert_eq!(
            app.back[1].path.as_deref(),
            Some(moved_link_b.as_path()),
            "history back place must agree with the moved tab"
        );

        app.trash_confirm = Some(moved_link_dir.clone());
        let mut time = 0.0;
        drive(
            &ctx,
            &mut app,
            &mut time,
            vec![shortcut(egui::Key::Enter, egui::Modifiers::NONE)],
        );

        assert!(real_a.exists());
        assert!(!matches!(app.tabs[0].banner, Some(Banner::DiskMissing)));
        assert!(!matches!(app.tabs[0].disk, Some(Banner::DiskMissing)));
        assert!(matches!(app.tabs[1].banner, Some(Banner::DiskMissing)));
        assert!(matches!(app.tabs[1].disk, Some(Banner::DiskMissing)));
    }

    #[test]
    fn sidebar_show_all_opens_json_in_read_only_preview_and_double_click_pins() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let cfg = dir.path().join("notes.txt");
        fs::write(&note, "# Title\n\nhello\n").unwrap();
        fs::write(&cfg, "name = inkmark\n").unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.app.sidebar.visible = true;
        run.frame(vec![]);
        run.frame(vec![]);

        assert!(!run.app.browser.show_all());
        assert!(run.text_rect("notes.txt").is_none());

        run.click_text("All files");
        assert!(run.app.browser.show_all());
        let at_cfg = run.row_center(&cfg);
        run.click_pos(at_cfg, egui::PointerButton::Primary);
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(cfg.as_path()));
        assert!(run.app.tab().preview);
        assert!(run.app.tab().is_read_only());
        assert!(run.app.tab().parse().is_none());
        assert!(run.app.tab().live().is_none());
        assert!(run.app.tab().code.read_only);

        run.click_pos(at_cfg, egui::PointerButton::Primary);
        run.click_pos(at_cfg, egui::PointerButton::Primary);
        assert_eq!(run.app.tab().doc.path(), Some(cfg.as_path()));
        assert!(!run.app.tab().preview);
        assert!(run.app.tab().is_read_only());
    }

    #[test]
    fn read_only_tab_renders_full_width_and_preserves_markdown_mode() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let cfg = dir.path().join("notes.txt");
        fs::write(&note, "# Heading\n\nbody\n").unwrap();
        fs::write(&cfg, "key = value\n").unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.app.sidebar.visible = false;
        run.app.layout.outline_visible = false;
        run.app.mode = Mode::Split;
        run.settle();

        run.app.open_tab(cfg.clone(), true);
        run.frame(vec![]);
        run.frame(vec![]);

        assert!(run.app.tab().is_read_only());
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert_eq!(run.app.mode, Mode::Split);
        assert!(run.app.tab().code.has_focus(&run.ctx));

        run.click_tab("note.md");
        run.settle();
        assert!(!run.app.tab().is_read_only());
        assert_eq!(run.app.mode, Mode::Split);

        run.app.mode = Mode::Live;
        run.app.focus_pane(&run.ctx.clone(), Pane::Live);
        run.frame(vec![]);
        run.click_tab("notes.txt");
        run.frame(vec![]);
        assert!(run.app.tab().is_read_only());
        assert_eq!(run.app.mode, Mode::Live);
        run.click_tab("note.md");
        run.settle();
        assert!(!run.app.tab().is_read_only());
        assert_eq!(run.app.mode, Mode::Live);
    }

    #[test]
    fn read_only_tab_blocks_edits_save_replace_and_mode_keys_but_allows_find_copy_and_empty_outline()
     {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let cfg = dir.path().join("notes.txt");
        let original = "alpha = beta\ngamma = alpha\n";
        fs::write(&note, "# Heading One\n\n## Heading Two\n").unwrap();
        fs::write(&cfg, original).unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.app.layout.outline_visible = true;
        run.app.mode = Mode::Split;
        run.settle();
        assert_eq!(run.app.outline.rows().len(), 2);

        let (hook, dialog_kinds) = mpsc::channel();
        run.app.dialog_hook = Some(hook);

        run.app.open_tab(cfg.clone(), true);
        run.frame(vec![]);
        run.frame(vec![]);

        assert!(run.text_rect("read-only").is_some());
        assert!(run.app.outline.rows().is_empty());
        assert!(run.text_rect("No headings").is_some());

        let cmd = egui::Modifiers::COMMAND;
        let cmd_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::S, cmd);
        run.key(egui::Key::S, cmd_shift);
        assert!(dialog_kinds.try_recv().is_err());

        run.key(egui::Key::H, cmd);
        assert!(!run.app.find_open);

        run.key(egui::Key::E, cmd);
        assert_eq!(run.app.mode, Mode::Split);
        run.key(egui::Key::Num1, cmd);
        assert_eq!(run.app.mode, Mode::Split);
        run.key(egui::Key::Num2, cmd);
        assert_eq!(run.app.mode, Mode::Split);

        run.frame(vec![egui::Event::Text("mutated".into())]);
        run.frame(vec![egui::Event::Cut]);
        run.frame(vec![egui::Event::Paste("injected".into())]);
        run.key(egui::Key::Z, cmd);
        run.key(egui::Key::Y, cmd);
        assert_eq!(text(&run.app), original);
        assert!(!run.app.tab().doc.is_dirty());

        run.app.after_save.defer_window();
        run.app.save();
        assert!(run.app.after_save.is_empty());
        assert_eq!(fs::read_to_string(&cfg).unwrap(), original);
        assert!(!run.app.tab().doc.is_dirty());

        let ctx = run.ctx.clone();
        run.app.insert_snippet(&ctx, "**bold**");
        assert_eq!(text(&run.app), original);
        assert!(!run.app.tab().doc.is_dirty());

        run.key(egui::Key::F, cmd);
        run.frame(vec![]);
        assert!(run.app.find_open);
        assert!(run.text_rect("Replace").is_none());
        run.frame(vec![egui::Event::Text("alpha".into())]);
        run.frame(vec![]);
        assert_eq!(run.app.tab().find.match_count(), 2);
        let first_sel = run.app.selection().range();
        assert_eq!(run.app.tab().doc.slice(first_sel.clone()), "alpha");

        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        run.frame(vec![]);
        assert!(!run.app.find_open);
        run.frame(vec![egui::Event::Copy]);
        let copied =
            run.out.platform_output.commands.iter().any(
                |cmd| matches!(cmd, egui::OutputCommand::CopyText(copied) if copied == "alpha"),
            );
        assert!(copied, "expected Ctrl+C / Copy to copy selected text");
        assert_eq!(text(&run.app), original);
        assert!(!run.app.tab().doc.is_dirty());
    }

    #[test]
    fn opening_missing_or_invalid_utf8_preview_text_sets_error_without_creating_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        fs::write(&note, "hello\n").unwrap();

        let missing = dir.path().join("missing.txt");
        let binary = dir.path().join("binary.txt");
        fs::write(&binary, [0xff, 0xfe, 0x00, 0x80]).unwrap();

        let mut app = app(dir.path(), Some(note.clone()));
        assert_eq!(app.tabs.len(), 1);

        app.open_tab(missing.clone(), true);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tab().doc.path(), Some(note.as_path()));
        let err = app.error.as_deref().unwrap_or("");
        assert!(err.contains("missing.txt"), "unexpected error: {err:?}");

        app.error = None;
        app.open_tab(binary.clone(), true);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tab().doc.path(), Some(note.as_path()));
        let err = app.error.as_deref().unwrap_or("");
        assert!(
            err.contains("UTF-8") || err.contains("binary.txt"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn replace_document_across_kinds_updates_preview_sole_blank_and_parse_state() {
        let dir = tempfile::tempdir().unwrap();
        let first_md = dir.path().join("first.md");
        let second_md = dir.path().join("second.md");
        let cfg = dir.path().join("notes.txt");
        fs::write(&first_md, "# First Heading\n\nalpha\n").unwrap();
        fs::write(&second_md, "# Second Heading\n\nbeta\n").unwrap();
        fs::write(&cfg, "ok = true\n").unwrap();

        let blank_dir = tempfile::tempdir().unwrap();
        let mut blank = Run::new(blank_dir.path(), None);
        blank.app.mode = Mode::Split;
        assert_eq!(blank.app.tabs.len(), 1);
        blank.app.open_tab(cfg.clone(), true);
        blank.frame(vec![]);
        assert_eq!(blank.app.tabs.len(), 1);
        assert!(blank.app.tab().is_read_only());
        assert!(blank.app.tab().code.read_only);
        assert!(matches!(blank.app.tab().focus, Pane::Code));
        assert_eq!(blank.app.mode, Mode::Split);

        let mut run = Run::new(dir.path(), Some(first_md.clone()));
        run.app.mode = Mode::Live;
        run.settle();

        run.app.open_tab(second_md.clone(), false);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert!(run.app.tab().preview);
        assert!(!run.app.tab().is_read_only());
        assert!(matches!(run.app.tab().focus, Pane::Live));

        run.app.open_tab(cfg.clone(), false);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 2);
        assert!(run.app.tab().preview);
        assert!(run.app.tab().is_read_only());
        assert!(run.app.tab().code.read_only);
        assert!(matches!(run.app.tab().focus, Pane::Code));
        assert_eq!(run.app.mode, Mode::Live);

        run.app.open_tab(second_md.clone(), false);
        run.settle();
        assert_eq!(run.app.tabs.len(), 2);
        assert!(run.app.tab().preview);
        assert!(!run.app.tab().is_read_only());
        assert!(!run.app.tab().code.read_only);
        assert!(matches!(run.app.tab().focus, Pane::Live));
        assert_eq!(run.app.mode, Mode::Live);
        let tab = run.app.tab();
        let headings: Vec<String> = tab
            .parse()
            .unwrap()
            .output()
            .blocks
            .iter()
            .filter(|b| matches!(b.kind, inkmark_parse::BlockKind::Heading { .. }))
            .map(|b| tab.doc.slice(b.range.clone()).trim().to_string())
            .collect();
        assert_eq!(headings, vec!["# Second Heading"]);
    }

    #[test]
    fn path_changes_and_reloads_resync_tab_kind() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("doc.md");
        let txt_path = dir.path().join("doc.txt");
        let other_md = dir.path().join("other.md");
        fs::write(&md_path, "# Title\n").unwrap();
        fs::write(&other_md, "# Other\n").unwrap();

        let mut app = app(dir.path(), Some(md_path.clone()));
        app.mode = Mode::Live;
        assert!(!app.tab().is_read_only());

        let snapshot = app.snapshot_move(&md_path);
        fs::rename(&md_path, &txt_path).unwrap();
        app.moved(&md_path, &txt_path, &snapshot);
        assert!(app.tab().is_read_only());
        assert!(app.tab().code.read_only);
        assert!(matches!(app.tab().focus, Pane::Code));

        let snapshot = app.snapshot_move(&txt_path);
        fs::rename(&txt_path, &md_path).unwrap();
        app.moved(&txt_path, &md_path, &snapshot);
        assert!(!app.tab().is_read_only());
        assert!(!app.tab().code.read_only);
        assert!(matches!(app.tab().focus, Pane::Live));
        type_into(&mut app, "edited\n");
        app.save();
        app.flush_saves();
        assert!(!app.tab().doc.is_dirty());

        app.push_tab(Document::default());
        type_into(&mut app, "saved = 1\n");
        let saved_txt = dir.path().join("saved.txt");
        app.save_as(saved_txt.clone());
        app.flush_saves();
        assert!(app.tab().is_read_only());
        assert!(app.tab().code.read_only);
        assert!(matches!(app.tab().focus, Pane::Code));

        fs::write(&saved_txt, "saved = 2\n").unwrap();
        app.reload();
        assert!(app.tab().is_read_only());
        assert!(app.tab().code.read_only);
        assert_eq!(text(&app), "saved = 2\n");

        let bg_index = app.active;
        app.open_tab(other_md.clone(), true);
        assert_ne!(app.active, bg_index);
        fs::write(&saved_txt, "saved = 3\n").unwrap();
        app.tabs[bg_index].kind =
            app.make_markdown_kind(app.tabs[bg_index].id, &app.tabs[bg_index].doc);
        app.tabs[bg_index].code.read_only = false;
        app.reload_silently(bg_index);
        assert!(app.tabs[bg_index].is_read_only());
        assert!(app.tabs[bg_index].code.read_only);
        assert_eq!(
            app.tabs[bg_index]
                .doc
                .slice(0..app.tabs[bg_index].doc.len()),
            "saved = 3\n"
        );
    }

    #[test]
    fn following_preview_text_link_opens_read_only_tab_and_supports_back_forward() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let settings = dir.path().join("settings.xml");
        let exe = dir.path().join("app.exe");
        fs::write(&settings, "<settings theme=\"dark\" />\n").unwrap();
        fs::write(&exe, "MZ").unwrap();
        symlink("/dev/zero", dir.path().join("zero.xml")).unwrap();
        symlink(&exe, dir.path().join("sneaky.xml")).unwrap();
        fs::write(
            &note,
            "Intro.\n\nSee [settings](settings.xml), [zero](zero.xml), and [sneaky](sneaky.xml).\n",
        )
        .unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        let clicked_from = text(&run.app).find("Intro").unwrap() + 2;
        run.app.jump_to(clicked_from);
        run.frame(vec![]);

        run.app.follow(text(&run.app).find("zero").unwrap());
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 1);
        let zero_hint = run.app.hint.as_ref().map(|(h, _)| h.as_str()).unwrap_or("");
        assert!(
            zero_hint.contains("regular file"),
            "unexpected hint: {zero_hint:?}"
        );

        run.app.hint = None;
        run.app.follow(text(&run.app).find("sneaky").unwrap());
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 1);
        let sneaky_hint = run.app.hint.as_ref().map(|(h, _)| h.as_str()).unwrap_or("");
        assert!(
            sneaky_hint.contains("sneaky.xml") && sneaky_hint.contains("app.exe"),
            "unexpected hint: {sneaky_hint:?}"
        );

        run.app.follow(text(&run.app).find("settings").unwrap());
        run.frame(vec![]);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 2);
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert!(same_file(run.app.tab().doc.path().unwrap(), &settings));

        run.key(egui::Key::ArrowLeft, egui::Modifiers::ALT);
        run.settle();
        assert!(same_file(run.app.tab().doc.path().unwrap(), &note));
        assert_eq!(run.app.selection().head, clicked_from);

        run.key(egui::Key::ArrowRight, egui::Modifiers::ALT);
        run.frame(vec![]);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &settings));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
    }

    #[test]
    fn active_read_only_tab_reloads_silently_and_marks_missing_on_delete() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("notes.txt");
        let initial = "line 0\nline 1\nline 2\nline 3\nline 4\nline 5\n";
        fs::write(&cfg, initial).unwrap();

        let mut run = Run::new(dir.path(), Some(cfg.clone()));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));

        let caret = run.app.tab().doc.line_to_byte(3) + 2;
        run.app.jump_to(caret);
        let scroll = ScrollPos {
            line: 2,
            frac: 0.25,
        };
        run.app.tab_mut().code.set_scroll_pos(scroll);
        run.frame(vec![]);

        let updated = "line 0\nline 1\nline 2\nline 3 updated\nline 4\nline 5\n";
        fs::write(&cfg, updated).unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), updated);
        assert!(run.app.tab().banner.is_none());
        assert!(run.app.tab().disk.is_none());
        assert_eq!(run.app.selection().head, caret);
        assert_eq!(run.app.tab().code.scroll_pos().line, 2);

        let shorter = "short";
        fs::write(&cfg, shorter).unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), shorter);
        assert!(run.app.tab().banner.is_none());
        assert!(run.app.tab().disk.is_none());
        assert_eq!(run.app.selection().head, shorter.len());
        assert_eq!(run.app.tab().code.scroll_pos().line, 0);

        fs::remove_file(&cfg).unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), shorter);
        assert!(matches!(run.app.tab().disk, Some(Banner::DiskMissing)));
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskMissing)));
        assert!(run.text_rect("This file was deleted or moved.").is_some());
        assert!(run.text_rect("Saving will recreate it.").is_none());
    }

    #[test]
    fn read_only_tab_tracks_move_trash_close_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let cfg = dir.path().join("notes.txt");
        let renamed = dir.path().join("archive.txt");
        let content = "row 0\nrow 1\nrow 2\nrow 3\n";
        fs::write(&note, "# Note\n").unwrap();
        fs::write(&cfg, content).unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.app.trash = Box::new(FolderTrash(bin.path().to_path_buf()));
        run.app.open_tab(cfg.clone(), true);
        run.frame(vec![]);
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));

        let snapshot = run.app.snapshot_move(&cfg);
        fs::rename(&cfg, &renamed).unwrap();
        run.app.moved(&cfg, &renamed, &snapshot);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &renamed));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));

        let caret = run.app.tab().doc.line_to_byte(2) + 2;
        run.app.jump_to(caret);
        run.app
            .tab_mut()
            .code
            .set_scroll_pos(ScrollPos { line: 1, frac: 0.5 });
        run.frame(vec![]);

        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        assert!(run.app.confirm.is_none());
        assert_eq!(run.app.tabs.len(), 1);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &note));

        let shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::T, shift);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 2);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &renamed));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert_eq!(run.app.tab().code.selection().head, caret);
        assert_eq!(run.app.tab().code.scroll_pos().line, 1);

        run.app.apply_browser(&BrowserOutput {
            trash: Some(renamed.clone()),
            ..Default::default()
        });
        assert_eq!(run.app.trash_confirm, Some(renamed.clone()));
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!renamed.exists());
        assert!(bin.path().join("archive.txt").exists());
        assert_eq!(text(&run.app), content);
        assert!(matches!(run.app.tab().disk, Some(Banner::DiskMissing)));
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskMissing)));
    }

    #[test]
    fn session_restore_reopens_read_only_tab_with_caret_and_scroll() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let cfg = dir.path().join("notes.txt");
        fs::write(&note, "# Note\n").unwrap();
        fs::write(&cfg, "line 0\nline 1\nline 2\nline 3\n").unwrap();

        let mut first = Run::new(dir.path(), Some(note.clone()));
        first.app.open_tab(cfg.clone(), true);
        first.frame(vec![]);
        assert!(matches!(
            first.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));

        let caret = first.app.tab().doc.line_to_byte(2) + 3;
        first.app.jump_to(caret);
        first
            .app
            .tab_mut()
            .code
            .set_scroll_pos(ScrollPos { line: 1, frac: 0.5 });
        first.app.remember_session();

        let second = Run::new(dir.path(), None);
        assert_eq!(second.app.tabs.len(), 2);
        assert!(same_file(second.app.tabs[0].doc.path().unwrap(), &note));
        assert!(same_file(second.app.tabs[1].doc.path().unwrap(), &cfg));
        assert!(same_file(second.app.tab().doc.path().unwrap(), &cfg));
        assert!(matches!(
            second.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert!(second.app.tab().code.read_only);
        assert_eq!(second.app.tab().code.selection().head, caret);
        assert_eq!(second.app.tab().code.scroll_pos().line, 1);
        assert!((second.app.tab().code.scroll_pos().frac - 0.5).abs() < 0.001);
        assert!(second.app.error.is_none());
    }

    #[test]
    fn active_read_only_tab_recovers_after_delete_invalid_utf8_and_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        fs::write(&log, "initial\n").unwrap();

        let mut run = Run::new(dir.path(), Some(log.clone()));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));

        fs::remove_file(&log).unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskMissing)));

        fs::write(&log, "rotated\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "rotated\n");
        assert!(run.app.tab().banner.is_none());
        assert!(run.app.tab().disk.is_none());

        fs::write(&log, b"\xff\xfe invalid").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "rotated\n");
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(run.text_rect("Keep this view").is_some());
        assert!(run.text_rect("Keep mine").is_none());
        let failed_stamp = run.app.tab().failed_reload_stamp;
        assert!(failed_stamp.is_some());

        run.app.poll_tabs_on_disk();
        assert_eq!(run.app.tab().failed_reload_stamp, failed_stamp);
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));

        fs::write(&log, "recovered\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "recovered\n");
        assert!(run.app.tab().banner.is_none());
        assert!(run.app.tab().disk.is_none());
        assert!(run.app.tab().failed_reload_stamp.is_none());

        let big = "a".repeat(SILENT_RELOAD_MAX_BYTES as usize + 16);
        fs::write(&log, &big).unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "recovered\n");
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(run.text_rect("Keep this view").is_some());

        run.app.reload();
        run.frame(vec![]);
        assert_eq!(run.app.tab().doc.len(), big.len());
        assert!(run.app.tab().banner.is_none());

        fs::write(&log, "small again\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "small again\n");
        assert!(run.app.tab().banner.is_none());
    }

    #[test]
    fn preview_text_link_falls_back_to_external_app_only_for_safe_document_types() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let csv = dir.path().join("legacy.csv");
        let exec_txt = dir.path().join("run.txt");
        let json = dir.path().join("corrupt.json");
        fs::write(&csv, b"a,b\n\xff\xfe\n").unwrap();
        fs::write(&exec_txt, b"\xff\xfe\n").unwrap();
        fs::set_permissions(&exec_txt, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&json, b"\xff\xfe\n").unwrap();
        fs::write(
            &note,
            "See [csv](legacy.csv), [exec](run.txt), and [json](corrupt.json).\n",
        )
        .unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.frame(vec![]);

        run.app.follow(text(&run.app).find("csv").unwrap());
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 1);
        assert!(run.app.error.is_none());
        assert_eq!(
            run.app.opened_urls,
            vec![csv.canonicalize().unwrap().to_string_lossy().into_owned()]
        );

        run.app.follow(text(&run.app).find("exec").unwrap());
        run.frame(vec![]);
        assert_eq!(run.app.opened_urls.len(), 1);
        assert!(run.app.error.is_some());

        run.app.error = None;
        run.app.follow(text(&run.app).find("json").unwrap());
        run.frame(vec![]);
        assert_eq!(run.app.opened_urls.len(), 1);
        assert!(run.app.error.is_some());
    }

    #[test]
    fn active_clean_markdown_tab_reloads_silently_keeping_and_clamping_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        let body: String = (0..80).map(|i| format!("line {i} stays\n")).collect();
        fs::write(&path, &body).unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        let caret = r.app.tab().doc.line_to_byte(40);
        r.app.jump_to(caret);
        {
            let tab = r.app.tab_mut();
            let pos = inkmark_view::ScrollPos {
                line: 10,
                frac: 0.0,
            };
            tab.code.set_scroll_pos(pos);
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(&tab.doc, parse.output(), pos);
            }
        }

        let mut extended = body.clone();
        extended.push_str("appended by agent\n");
        fs::write(&path, &extended).unwrap();
        r.check_disk_now();
        r.settle();

        assert_eq!(text(&r.app), extended);
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().disk.is_none());
        assert_eq!(r.app.tab().code.selection().head, caret);
        assert_eq!(r.app.tab().live().unwrap().selection().head, caret);
        assert_eq!(r.app.tab().code.scroll_pos().line, 10);
        assert_eq!(
            r.app
                .tab()
                .live()
                .unwrap()
                .scroll_pos(&r.app.tab().doc, r.app.tab().parse().unwrap().output())
                .line,
            10
        );

        let short = "short\n";
        fs::write(&path, short).unwrap();
        r.check_disk_now();
        r.settle();

        assert_eq!(text(&r.app), short);
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().disk.is_none());
        assert_eq!(r.app.tab().code.selection().head, short.len());
        assert_eq!(r.app.tab().live().unwrap().selection().head, short.len());
        assert!(r.app.tab().code.scroll_pos().line < r.app.tab().doc.line_count());
        assert!(
            r.app
                .tab()
                .live()
                .unwrap()
                .scroll_pos(&r.app.tab().doc, r.app.tab().parse().unwrap().output())
                .line
                < r.app.tab().doc.line_count()
        );
    }

    #[test]
    fn active_clean_markdown_tab_over_size_limit_prompts_instead_of_reloading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "small\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        let big = "a".repeat(SILENT_RELOAD_MAX_BYTES as usize + 16);
        fs::write(&path, &big).unwrap();
        r.check_disk_now();

        assert_eq!(text(&r.app), "small\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));
    }

    #[test]
    fn active_dirty_markdown_tab_prompts_instead_of_reloading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "initial\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        type_into(&mut r.app, "mine\n");
        fs::write(&path, "agent change\n").unwrap();
        r.check_disk_now();

        assert_eq!(text(&r.app), "initial\nmine\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));
    }

    #[test]
    fn editor_reload_ask_disables_silent_reload_and_hot_reloads_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let config = dir.path().join("config.toml");
        fs::write(&a, "a1\n").unwrap();
        fs::write(&b, "b1\n").unwrap();
        fs::write(&config, "[editor]\nreload = \"ask\"\n").unwrap();

        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(b.clone());
        r.settle();
        r.app.apply_settings_from(Some(&config), |_| None);
        assert!(r.app.error.is_none());
        assert_eq!(r.app.settings.reload, config::ReloadMode::Ask);

        // Active clean tab (b.md) prompts instead of silently reloading.
        fs::write(&b, "b2\n").unwrap();
        r.check_disk_now();
        assert_eq!(text(&r.app), "b1\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));

        // Background clean tab (a.md) is marked DiskChanged and shows banner when selected.
        fs::write(&a, "a2\n").unwrap();
        r.check_disk_now();
        assert_eq!(tab_text(&r.app, 0), "a1\n");
        assert!(matches!(r.app.tabs[0].disk, Some(Banner::DiskChanged)));
        assert!(r.app.tabs[0].banner.is_none());
        r.click_tab("a.md");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert_eq!(text(&r.app), "a1\n");

        // Acknowledge so tab 0 is clean with no pending banner before testing bad config.
        r.app.reload();
        assert_eq!(text(&r.app), "a2\n");
        assert!(r.app.tab().banner.is_none());

        // Bad value in config.toml sets an error and preserves the previous Ask setting.
        fs::write(&config, "[editor]\nreload = \"never\"\n").unwrap();
        r.app.apply_settings_from(Some(&config), |_| None);
        assert!(
            r.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("editor.reload")),
            "{:?}",
            r.app.error
        );
        assert_eq!(r.app.settings.reload, config::ReloadMode::Ask);

        fs::write(&a, "a3\n").unwrap();
        r.check_disk_now();
        assert_eq!(text(&r.app), "a2\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));

        // Switching back to "auto" clears the config error and re-enables silent reload.
        r.app.reload();
        assert_eq!(text(&r.app), "a3\n");
        fs::write(&config, "[editor]\nreload = \"auto\"\n").unwrap();
        r.app.apply_settings_from(Some(&config), |_| None);
        assert!(r.app.error.is_none());
        assert_eq!(r.app.settings.reload, config::ReloadMode::Auto);

        fs::write(&a, "a4\n").unwrap();
        r.check_disk_now();
        assert_eq!(text(&r.app), "a4\n");
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().disk.is_none());
    }

    #[test]
    fn active_clean_markdown_tab_does_not_reload_silently_during_ime_preedit() {
        let preedit = || {
            egui::Event::Ime(egui::ImeEvent::Preedit {
                text: "にほ".into(),
                active_range_chars: None,
            })
        };

        // Code pane preedit blocks silent reload.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("code.md");
            fs::write(&path, "initial\n").unwrap();

            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.app.tab_mut().code.request_focus(&r.ctx);
            r.frame(vec![]);
            assert!(r.app.tab().code.has_focus(&r.ctx));

            r.frame(vec![preedit()]);
            assert!(r.app.tab().is_composing());
            assert!(!r.app.tab().doc.is_dirty());

            fs::write(&path, "agent change\n").unwrap();
            r.check_disk_now();

            assert_eq!(text(&r.app), "initial\n");
            assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
            assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));
        }

        // Live pane preedit blocks silent reload.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("live.md");
            fs::write(&path, "initial\n").unwrap();

            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.app.tab_mut().live().unwrap().request_focus(&r.ctx);
            r.frame(vec![]);
            assert!(r.app.tab().live().unwrap().has_focus(&r.ctx));

            r.frame(vec![preedit()]);
            assert!(r.app.tab().is_composing());
            assert!(!r.app.tab().doc.is_dirty());

            fs::write(&path, "agent change\n").unwrap();
            r.check_disk_now();

            assert_eq!(text(&r.app), "initial\n");
            assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
            assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));
        }
    }

    #[test]
    fn active_silent_reload_clamps_multibyte_crlf_bom_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bom_crlf.md");
        fs::write(&path, b"\xEF\xBB\xBFabcdef\r\nghij\r\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        assert_eq!(text(&r.app), "abcdef\nghij\n");
        // Byte offset 2 sits inside the first 3-byte UTF-8 scalar after rewrite.
        r.app.jump_to(2);
        assert_eq!(r.app.tab().code.selection().head, 2);
        assert_eq!(r.app.tab().live().unwrap().selection().head, 2);

        fs::write(&path, "\u{FEFF}あい\r\nう\r\n").unwrap();
        r.check_disk_now();
        r.settle();

        let reloaded = text(&r.app);
        assert_eq!(reloaded, "あい\nう\n");
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().disk.is_none());

        let code_head = r.app.tab().code.selection().head;
        let live_head = r.app.tab().live().unwrap().selection().head;
        assert!(reloaded.is_char_boundary(code_head));
        assert!(reloaded.is_char_boundary(live_head));
        assert_eq!(code_head, 0);
        assert_eq!(live_head, 0);
    }

    #[test]
    fn active_deleted_markdown_tab_does_not_reload_silently_when_recreated_without_dismiss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.md");
        fs::write(&path, "original\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        fs::remove_file(&path).unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskMissing)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskMissing)));

        fs::write(&path, "recreated\n").unwrap();
        r.check_disk_now();
        assert_eq!(text(&r.app), "original\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));
    }

    #[test]
    fn crash_recovery_debounce_writes_swap_and_save_deletes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "initial\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("edited ".into())]);
        assert!(r.app.tab().doc.is_dirty());
        assert!(r.app.tab().recovery_due.is_some());
        let rec_dir = dir.path().join("recovery");
        assert!(
            recovery::scan_recovery_dir(&rec_dir).entries.is_empty(),
            "swap should wait for debounce"
        );
        // Original file on disk is untouched.
        assert_eq!(fs::read_to_string(&path).unwrap(), "initial\n");

        // Advance past the 3s debounce.
        let due = r.app.tab().recovery_due.unwrap();
        let ctx = r.ctx.clone();
        r.app.sync_recovery_at(&ctx, due);
        let swaps = recovery::scan_recovery_dir(&rec_dir).entries;
        assert_eq!(swaps.len(), 1);
        assert_eq!(swaps[0].body, b"edited initial\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "initial\n");

        // Saving updates disk and deletes the swap.
        r.app.save();
        r.wait_saves();
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited initial\n");
        assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
    }

    #[test]
    fn crash_recovery_restart_with_agent_edited_newer_disk_file_restore_and_keep_disk() {
        // Restore path (including CRLF+BOM preservation).
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("crlf.md");
            fs::write(&path, b"\xEF\xBB\xBFline1\r\n").unwrap();

            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.frame(vec![egui::Event::Text("unsaved ".into())]);
            r.app.flush_recovery_now();
            assert_eq!(
                recovery::scan_recovery_dir(&dir.path().join("recovery"))
                    .entries
                    .len(),
                1
            );
            drop(r);

            // Agent modifies the file on disk *after* the swap (newer mtime).
            fs::write(&path, b"\xEF\xBB\xBFagent version\r\n").unwrap();

            let mut r = Run::new(dir.path(), None);
            assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
            assert!(r.text_rect("Restore").is_some());
            assert!(r.text_rect("Keep disk").is_some());
            assert_eq!(text(&r.app), "agent version\n");

            r.click_text("Restore");
            r.frame(vec![]);
            assert!(r.app.tab().banner.is_none());
            assert!(r.app.tab().doc.is_dirty());
            assert_eq!(text(&r.app), "unsaved line1\n");
            assert_eq!(r.app.tab().doc.encoding().line_ending, LineEnding::CrLf);
            assert!(r.app.tab().doc.encoding().bom);
            // Swap stays alive until saved.
            assert_eq!(
                recovery::scan_recovery_dir(&dir.path().join("recovery"))
                    .entries
                    .len(),
                1
            );

            r.app.save();
            r.wait_saves();
            assert!(!r.app.tab().doc.is_dirty());
            assert_eq!(fs::read(&path).unwrap(), b"\xEF\xBB\xBFunsaved line1\r\n");
            assert!(
                recovery::scan_recovery_dir(&dir.path().join("recovery"))
                    .entries
                    .is_empty()
            );
        }

        // Keep disk path.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("note.md");
            fs::write(&path, "old\n").unwrap();

            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.frame(vec![egui::Event::Text("mine ".into())]);
            r.app.flush_recovery_now();
            drop(r);

            fs::write(&path, "agent version\n").unwrap();

            let mut r = Run::new(dir.path(), None);
            assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
            r.click_text("Keep disk");
            r.frame(vec![]);
            assert!(r.app.tab().banner.is_none());
            assert!(!r.app.tab().doc.is_dirty());
            assert_eq!(text(&r.app), "agent version\n");
            assert!(
                recovery::scan_recovery_dir(&dir.path().join("recovery"))
                    .entries
                    .is_empty()
            );
        }
    }

    #[test]
    fn crash_recovery_matching_disk_bytes_silently_deletes_swap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same.md");
        fs::write(&path, "old\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("new ".into())]);
        r.app.flush_recovery_now();
        assert_eq!(
            recovery::scan_recovery_dir(&dir.path().join("recovery"))
                .entries
                .len(),
            1
        );
        drop(r);

        // Disk already has the exact same bytes as the swap.
        fs::write(&path, "new old\n").unwrap();

        let r = Run::new(dir.path(), None);
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().recovery.is_none());
        assert_eq!(text(&r.app), "new old\n");
        assert!(
            recovery::scan_recovery_dir(&dir.path().join("recovery"))
                .entries
                .is_empty()
        );
    }

    #[test]
    fn crash_recovery_untitled_draft_keep_and_discard() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");

        let mut r = Run::new(dir.path(), None);
        r.frame(vec![egui::Event::Text("my draft".into())]);
        r.app.flush_recovery_now();
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);
        drop(r);

        // Restart: untitled draft reopens with Keep / Discard banner.
        let mut r = Run::new(dir.path(), None);
        assert_eq!(r.app.tabs.len(), 1);
        assert!(r.app.tab().doc.path().is_none());
        assert!(r.app.tab().doc.is_dirty());
        assert_eq!(text(&r.app), "my draft");
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        assert!(r.text_rect("Keep").is_some());
        assert!(r.text_rect("Discard").is_some());

        // Keep retains the dirty draft and keeps the swap alive.
        r.click_text("Keep");
        r.frame(vec![]);
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().doc.is_dirty());
        assert_eq!(text(&r.app), "my draft");
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);
        drop(r);

        // Restart again and click Discard: swap deleted and tab closed.
        let mut r = Run::new(dir.path(), None);
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        r.click_text("Discard");
        r.frame(vec![]);
        assert!(r.app.tabs.is_empty());
        assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
    }

    #[test]
    fn crash_recovery_discard_tab_and_discard_window_delete_swaps() {
        // CloseTab -> Discard, then Close -> Discard.
        {
            let dir = tempfile::tempdir().unwrap();
            let rec_dir = dir.path().join("recovery");
            let a = dir.path().join("a.md");
            let b = dir.path().join("b.md");
            fs::write(&a, "a\n").unwrap();
            fs::write(&b, "b\n").unwrap();

            let mut r = Run::new(dir.path(), Some(a.clone()));
            r.frame(vec![egui::Event::Text("1 ".into())]);
            r.app.open(b.clone());
            r.settle();
            r.frame(vec![egui::Event::Text("2 ".into())]);
            r.app.flush_recovery_now();
            assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 2);

            // Discard tab 1 (b.md).
            r.app.close_tab(1);
            r.frame(vec![]);
            r.click_text("Discard");
            r.frame(vec![]);
            assert_eq!(r.app.tabs.len(), 1);
            assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);

            // Discard window (a.md).
            r.close_window();
            r.frame(vec![]);
            r.click_text("Discard");
            r.frame(vec![]);
            assert!(r.app.close_allowed);
            assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
        }

        // CloseAll -> Discard all.
        {
            let dir = tempfile::tempdir().unwrap();
            let rec_dir = dir.path().join("recovery");
            let a = dir.path().join("a.md");
            let b = dir.path().join("b.md");
            fs::write(&a, "a\n").unwrap();
            fs::write(&b, "b\n").unwrap();

            let mut r = Run::new(dir.path(), Some(a.clone()));
            r.frame(vec![egui::Event::Text("1 ".into())]);
            r.app.open(b.clone());
            r.settle();
            r.frame(vec![egui::Event::Text("2 ".into())]);
            r.app.flush_recovery_now();
            assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 2);

            r.close_window();
            r.frame(vec![]);
            r.click_text("Discard all");
            r.frame(vec![]);
            assert!(r.app.close_allowed);
            assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
        }
    }

    #[test]
    fn crash_recovery_undo_back_to_clean_deletes_swap() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let path = dir.path().join("undo.md");
        fs::write(&path, "start\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("x".into())]);
        r.app.flush_recovery_now();
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);

        // Undo back to clean.
        assert!(r.app.tab_mut().doc.undo().is_some());
        assert!(!r.app.tab().doc.is_dirty());
        r.frame(vec![]);
        assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
    }

    #[test]
    fn crash_recovery_opening_file_after_folder_launch_triggers_banner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "disk\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("unsaved ".into())]);
        r.app.flush_recovery_now();
        drop(r);

        // Launch on folder (restore == false), then open note.md later.
        let mut r = Run::new(dir.path(), Some(dir.path().to_path_buf()));
        assert!(r.app.tab().banner.is_none());
        r.app.open(path);
        r.frame(vec![]);
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        assert!(r.text_rect("Restore").is_some());
        assert!(r.text_rect("Keep disk").is_some());
    }

    #[test]
    fn crash_recovery_blocks_silent_reload_while_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.md");
        fs::write(&path, "v1\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("unsaved ".into())]);
        r.app.flush_recovery_now();
        drop(r);

        let mut r = Run::new(dir.path(), None);
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        assert!(!r.app.can_reload_silently(0));

        // Another external edit arrives while the recovery banner is still up.
        fs::write(&path, "v2\n").unwrap();
        r.check_disk_now();
        assert_eq!(text(&r.app), "v1\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));

        // Clicking Keep disk reveals the queued DiskChanged banner.
        r.click_text("Keep disk");
        r.frame(vec![]);
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
    }

    #[test]
    fn crash_recovery_failed_write_surfaces_error_and_retries_once_writable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "initial\n").unwrap();

        // Point recovery/ at a symlink so writes fail with InvalidInput.
        let decoy = dir.path().join("decoy");
        fs::create_dir(&decoy).unwrap();
        let rec_dir = dir.path().join("recovery");
        std::os::unix::fs::symlink(&decoy, &rec_dir).unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("edit ".into())]);
        let edited_epoch = r.app.tab().doc.epoch();
        let due = r.app.tab().recovery_due.unwrap();
        let ctx = r.ctx.clone();
        r.app.sync_recovery_at(&ctx, due);

        // Error is surfaced, recovery_epoch did NOT advance, and retry is scheduled.
        assert!(
            r.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Couldn't save recovery copy")),
            "expected recovery error, got {:?}",
            r.app.error
        );
        assert_ne!(r.app.tab().recovery_epoch, edited_epoch);
        let retry_due = r.app.tab().recovery_due.expect("retry should be armed");
        assert!(retry_due > due);

        // Replace symlink with a real directory; retry succeeds and clears error.
        fs::remove_file(&rec_dir).unwrap();
        r.app.sync_recovery_at(&ctx, retry_due);
        assert_eq!(r.app.tab().recovery_epoch, edited_epoch);
        assert!(r.app.tab().recovery_due.is_none());
        assert!(r.app.error.is_none());
        let swaps = recovery::scan_recovery_dir(&rec_dir).entries;
        assert_eq!(swaps.len(), 1);
        assert_eq!(swaps[0].body, b"edit initial\n");
    }

    #[test]
    fn crash_recovery_rename_while_dirty_writes_before_delete_and_preserves_old_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let old_path = dir.path().join("old.md");
        let new_path = dir.path().join("new.md");
        fs::write(&old_path, "start\n").unwrap();

        let mut r = Run::new(dir.path(), Some(old_path.clone()));
        r.frame(vec![egui::Event::Text("dirty ".into())]);
        r.app.flush_recovery_now();
        let old_swap = r.app.tab().recovery_path.clone().unwrap();
        assert!(old_swap.exists());

        // Rename while dirty writes new swap and removes old swap.
        let snapshot = r.app.snapshot_move(&old_path);
        fs::rename(&old_path, &new_path).unwrap();
        r.app.moved(&old_path, &new_path, &snapshot);

        let new_swap = r.app.tab().recovery_path.clone().unwrap();
        assert_ne!(new_swap, old_swap);
        assert!(!old_swap.exists());
        assert!(new_swap.exists());
        assert!(recovery::find_file_swap(&rec_dir, &new_path).is_some());

        // Now block writes by pointing recovery_dir at a non-directory file.
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();
        r.app.recovery_dir = Some(blocker);
        let third_path = dir.path().join("third.md");
        let snapshot2 = r.app.snapshot_move(&new_path);
        fs::rename(&new_path, &third_path).unwrap();
        r.app.moved(&new_path, &third_path, &snapshot2);

        // Old swap is still intact on disk and error is surfaced.
        assert!(new_swap.exists());
        assert_eq!(
            r.app.tab().recovery_path.as_deref(),
            Some(new_swap.as_path())
        );
        assert!(
            r.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Couldn't save recovery copy"))
        );
    }

    #[test]
    fn crash_recovery_rename_while_recovery_banner_up_retargets_swap() {
        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("old.md");
        let new_path = dir.path().join("renamed.md");
        fs::write(&old_path, "disk\n").unwrap();

        let mut r = Run::new(dir.path(), Some(old_path.clone()));
        r.frame(vec![egui::Event::Text("recovered ".into())]);
        r.app.flush_recovery_now();
        drop(r);

        // Restart so Recovery banner is up on old.md.
        let mut r = Run::new(dir.path(), None);
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        let old_swap = r.app.tab().recovery_path.clone().unwrap();

        // Rename old.md -> renamed.md while Recovery banner is still unresolved.
        let snapshot = r.app.snapshot_move(&old_path);
        fs::rename(&old_path, &new_path).unwrap();
        r.app.moved(&old_path, &new_path, &snapshot);
        assert!(!old_swap.exists());
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        drop(r);

        // Restart again: swap attaches to renamed.md and restores the edits.
        let mut r = Run::new(dir.path(), None);
        assert_eq!(r.app.tab().doc.path(), Some(new_path.as_path()));
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        r.click_text("Restore");
        r.frame(vec![]);
        assert_eq!(text(&r.app), "recovered disk\n");
    }

    #[test]
    fn crash_recovery_window_discard_preserves_nondirty_recovery_tab_swap() {
        // Both Confirm::Close(id) (1 dirty tab + 1 clean Recovery tab) and
        // Confirm::CloseAll (2 dirty tabs + 1 clean Recovery tab) must leave
        // the clean Recovery tab's swap untouched.
        for two_dirty in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let rec_dir = dir.path().join("recovery");
            let rec_file = dir.path().join("rec.md");
            let dirty_a = dir.path().join("a.md");
            let dirty_b = dir.path().join("b.md");
            fs::write(&rec_file, "disk\n").unwrap();
            fs::write(&dirty_a, "a\n").unwrap();
            fs::write(&dirty_b, "b\n").unwrap();

            // Create a pending swap for rec.md.
            let mut r = Run::new(dir.path(), Some(rec_file.clone()));
            r.frame(vec![egui::Event::Text("unsaved ".into())]);
            r.app.flush_recovery_now();
            drop(r);

            // Restart: rec.md has Banner::Recovery and is NOT dirty.
            let mut r = Run::new(dir.path(), None);
            assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
            assert!(!r.app.tab().doc.is_dirty());

            // Open and dirty a.md (and optionally b.md).
            r.app.open(dirty_a.clone());
            r.settle();
            r.frame(vec![egui::Event::Text("1 ".into())]);
            if two_dirty {
                r.app.open(dirty_b.clone());
                r.settle();
                r.frame(vec![egui::Event::Text("2 ".into())]);
            }
            r.app.flush_recovery_now();

            r.close_window();
            r.frame(vec![]);
            r.click_text(if two_dirty { "Discard all" } else { "Discard" });
            r.frame(vec![]);
            assert!(r.app.close_allowed);

            // rec.md's swap is preserved; dirty tab swap(s) are deleted.
            let swaps = recovery::scan_recovery_dir(&rec_dir).entries;
            assert_eq!(swaps.len(), 1);
            assert!(recovery::find_file_swap(&rec_dir, &rec_file).is_some());
        }
    }

    #[test]
    fn crash_recovery_save_as_preserves_destination_swap() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let dest = dir.path().join("dest.md");
        let src = dir.path().join("src.md");
        fs::write(&dest, "dest disk\n").unwrap();
        fs::write(&src, "src disk\n").unwrap();

        // Create a crash swap belonging to dest.md.
        let mut r = Run::new(dir.path(), Some(dest.clone()));
        r.frame(vec![egui::Event::Text("dest crash ".into())]);
        r.app.flush_recovery_now();
        drop(r);
        assert!(recovery::find_file_swap(&rec_dir, &dest).is_some());

        // Launch on folder, open src.md, edit it, and Save As onto dest.md.
        let mut r = Run::new(dir.path(), Some(dir.path().to_path_buf()));
        r.app.open(src.clone());
        r.settle();
        r.frame(vec![egui::Event::Text("src edit ".into())]);
        r.app.flush_recovery_now();
        assert!(recovery::find_file_swap(&rec_dir, &src).is_some());

        r.app.save_as(dest.clone());
        r.wait_saves();
        // src.md's swap is deleted, while dest.md's pre-existing crash swap is preserved.
        assert!(recovery::find_file_swap(&rec_dir, &src).is_none());
        let dest_swap = recovery::find_file_swap(&rec_dir, &dest).expect("dest swap preserved");
        assert_eq!(dest_swap.body, b"dest crash dest disk\n");
    }

    #[test]
    fn crash_recovery_typing_during_banner_drops_banner_and_backs_up_new_edits() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let path = dir.path().join("note.md");
        fs::write(&path, "disk\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("old crash ".into())]);
        r.app.flush_recovery_now();
        drop(r);

        let mut r = Run::new(dir.path(), None);
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        assert!(r.app.tab().recovery.is_some());

        // User types while the Recovery banner is up.
        r.frame(vec![egui::Event::Text("fresh ".into())]);
        assert!(r.app.tab().recovery.is_none());
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().recovery_due.is_some());
        // Old swap stays on disk until debounce expires.
        let before = recovery::find_file_swap(&rec_dir, &path).unwrap();
        assert_eq!(before.body, b"old crash disk\n");

        // After debounce, new edits replace the swap.
        let due = r.app.tab().recovery_due.unwrap();
        let ctx = r.ctx.clone();
        r.app.sync_recovery_at(&ctx, due);
        let after = recovery::find_file_swap(&rec_dir, &path).unwrap();
        assert_eq!(after.body, b"fresh disk\n");
    }

    #[test]
    fn crash_recovery_undo_after_restore_returns_clean_restores_encoding_and_deletes_swap() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let path = dir.path().join("enc.md");
        fs::write(&path, b"\xEF\xBB\xBFline\r\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.frame(vec![egui::Event::Text("unsaved ".into())]);
        r.app.flush_recovery_now();
        drop(r);

        // Disk file is rewritten with LF and no BOM.
        fs::write(&path, b"disk lf\n").unwrap();

        let mut r = Run::new(dir.path(), None);
        assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
        assert_eq!(r.app.tab().doc.encoding().line_ending, LineEnding::Lf);
        assert!(!r.app.tab().doc.encoding().bom);

        r.click_text("Restore");
        r.frame(vec![]);
        assert!(r.app.tab().doc.is_dirty());
        assert_eq!(r.app.tab().doc.encoding().line_ending, LineEnding::CrLf);
        assert!(r.app.tab().doc.encoding().bom);
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);

        // Undo reverts to disk text and LF/no-BOM encoding, returns to clean, and deletes swap.
        assert!(r.app.tab_mut().doc.undo().is_some());
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(text(&r.app), "disk lf\n");
        assert_eq!(r.app.tab().doc.encoding().line_ending, LineEnding::Lf);
        assert!(!r.app.tab().doc.encoding().bom);
        r.frame(vec![]);
        assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
    }

    #[test]
    fn crash_recovery_missing_on_disk_shows_restore_and_discard() {
        // Restore path.
        {
            let dir = tempfile::tempdir().unwrap();
            let rec_dir = dir.path().join("recovery");
            let path = dir.path().join("vanished.md");
            fs::write(&path, "original\n").unwrap();

            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.frame(vec![egui::Event::Text("saved in swap ".into())]);
            r.app.flush_recovery_now();
            drop(r);

            fs::remove_file(&path).unwrap();

            let mut r = Run::new(dir.path(), None);
            assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
            assert!(r.text_rect("Restore").is_some());
            assert!(r.text_rect("Discard").is_some());

            r.click_text("Restore");
            r.frame(vec![]);
            assert!(r.app.tab().banner.is_none());
            assert!(r.app.tab().doc.is_dirty());
            assert_eq!(text(&r.app), "saved in swap original\n");
            assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);
        }

        // Discard path.
        {
            let dir = tempfile::tempdir().unwrap();
            let rec_dir = dir.path().join("recovery");
            let path = dir.path().join("vanished.md");
            fs::write(&path, "original\n").unwrap();

            let mut r = Run::new(dir.path(), Some(path.clone()));
            r.frame(vec![egui::Event::Text("saved in swap ".into())]);
            r.app.flush_recovery_now();
            drop(r);

            fs::remove_file(&path).unwrap();

            let mut r = Run::new(dir.path(), None);
            assert!(matches!(r.app.tab().banner, Some(Banner::Recovery)));
            r.click_text("Discard");
            r.frame(vec![]);
            assert!(r.app.tabs.is_empty());
            assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
        }
    }

    #[test]
    fn crash_recovery_invalid_utf8_swap_surfaces_error_naming_swap_file() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        fs::create_dir_all(&rec_dir).unwrap();
        let bad_swap = rec_dir.join("untitled-badutf8.swp");
        fs::write(&bad_swap, b"inkmark-recovery-1\npath 0\n\n\xff\xfeinvalid").unwrap();

        let r = Run::new(dir.path(), None);
        let err = r.app.error.as_deref().expect("error should be surfaced");
        assert!(
            err.contains("untitled-badutf8.swp"),
            "error should name the swap file, got: {err}"
        );
    }

    #[test]
    fn editable_plain_text_tabs_edit_save_replace_preserve_mode_and_skip_read_only_badge() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        fs::write(&note, "# Heading\n\nbody\n").unwrap();

        let files = [
            ("config.json", "{\"name\": \"old\"}\n"),
            ("ci.yaml", "name: old\n"),
            ("settings.toml", "name = \"old\"\n"),
            ("page.mdx", "export const name = \"old\";\n"),
        ];
        for (name, body) in &files {
            fs::write(dir.path().join(name), body).unwrap();
        }

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.app.layout.outline_visible = true;
        run.app.mode = Mode::Split;
        run.settle();
        assert_eq!(run.app.outline.rows().len(), 1);

        let cmd = egui::Modifiers::COMMAND;
        for (name, body) in &files {
            let path = dir.path().join(name);
            run.app.open_tab(path.clone(), true);
            run.frame(vec![]);
            run.frame(vec![]);

            assert!(run.app.tab().is_plain_text(), "{name}");
            assert!(!run.app.tab().is_read_only(), "{name}");
            assert!(
                matches!(run.app.tab().kind, TabKind::PlainText { read_only: false }),
                "{name}"
            );
            assert!(run.app.tab().parse().is_none(), "{name}");
            assert!(run.app.tab().live().is_none(), "{name}");
            assert!(!run.app.tab().code.read_only, "{name}");
            assert_eq!(run.app.mode, Mode::Split, "{name}");
            assert!(run.text_rect("read-only").is_none(), "{name}");
            assert!(run.app.outline.rows().is_empty(), "{name}");
            assert!(run.text_rect("No headings").is_some(), "{name}");

            run.key(egui::Key::E, cmd);
            run.key(egui::Key::Num1, cmd);
            run.key(egui::Key::Num2, cmd);
            assert_eq!(run.app.mode, Mode::Split, "{name}");

            let ctx = run.ctx.clone();
            run.app.insert_snippet(&ctx, "**bold**");
            assert_eq!(text(&run.app), *body, "{name}");
            assert!(!run.app.tab().doc.is_dirty(), "{name}");

            run.frame(vec![egui::Event::Text("// ".into())]);
            assert!(run.app.tab().doc.is_dirty(), "{name}");
            let expected_after_type = format!("// {body}");
            assert_eq!(text(&run.app), expected_after_type, "{name}");
            run.key(egui::Key::S, cmd);
            run.wait_saves();
            assert!(!run.app.tab().doc.is_dirty(), "{name}");
            assert_eq!(fs::read_to_string(&path).unwrap(), expected_after_type);
        }

        run.key(egui::Key::H, cmd);
        run.frame(vec![]);
        assert!(run.app.find_open);
        assert!(run.text_rect("Replace").is_some());
        run.key(egui::Key::F, cmd);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("old".into())]);
        run.frame(vec![]);
        assert_eq!(run.app.tab().find.match_count(), 1);
        run.app.tab_mut().find.set_replacement("new");
        run.frame(vec![]);
        run.click_text("Replace all");
        run.frame(vec![]);
        assert!(text(&run.app).contains("new"));
        assert!(!text(&run.app).contains("old"));
        run.key(egui::Key::S, cmd);
        run.wait_saves();
        assert!(!run.app.tab().doc.is_dirty());

        run.click_tab("note.md");
        run.settle();
        assert!(!run.app.tab().is_plain_text());
        assert_eq!(run.app.mode, Mode::Split);

        let missing_json = dir.path().join("new.json");
        run.app.open_tab(missing_json.clone(), true);
        run.frame(vec![]);
        assert_eq!(run.app.tab().doc.path(), Some(missing_json.as_path()));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: false }
        ));
        assert_eq!(text(&run.app), "");
        assert!(run.app.error.is_none());
    }

    #[test]
    fn editable_plain_text_tab_follows_reload_setting_and_crash_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let yaml = dir.path().join("config.yaml");
        fs::write(&yaml, "version: 1\n").unwrap();

        let mut run = Run::new(dir.path(), Some(yaml.clone()));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: false }
        ));

        run.app.settings.reload = config::ReloadMode::Auto;
        fs::write(&yaml, "version: 2\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "version: 2\n");
        assert!(run.app.tab().banner.is_none());

        run.app.settings.reload = config::ReloadMode::Ask;
        fs::write(&yaml, "version: 3\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), "version: 2\n");
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(run.text_rect("Keep mine").is_some());
        assert!(run.text_rect("Keep this view").is_none());

        run.click_text("Reload");
        run.frame(vec![]);
        assert_eq!(text(&run.app), "version: 3\n");
        let ctx = run.ctx.clone();
        run.app.focus_pane(&ctx, Pane::Code);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("# draft\n".into())]);
        assert!(run.app.tab().doc.is_dirty());
        run.app.flush_recovery_now();
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);
        drop(run);

        let mut relaunched = Run::new(dir.path(), Some(yaml.clone()));
        assert!(matches!(
            relaunched.app.tab().kind,
            TabKind::PlainText { read_only: false }
        ));
        assert!(matches!(
            relaunched.app.tab().banner,
            Some(Banner::Recovery)
        ));
        relaunched.click_text("Restore");
        relaunched.frame(vec![]);
        assert_eq!(text(&relaunched.app), "# draft\nversion: 3\n");
        assert!(relaunched.app.tab().doc.is_dirty());
    }

    #[test]
    fn open_config_shortcut_creates_preserves_focuses_works_when_empty_and_reloads_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        fs::write(&note, "# Note\n").unwrap();
        let cfg = dir.path().join("xdg").join("inkmark").join("config.toml");

        let mut run = Run::new(dir.path(), None);
        run.app.font_files = vec![Some(cfg.clone())];
        run.app.tabs.clear();
        run.app.active = 0;
        run.frame(vec![]);
        assert!(run.app.tabs.is_empty());

        let cmd = egui::Modifiers::COMMAND;
        run.key(egui::Key::Comma, cmd);
        run.frame(vec![]);
        assert!(cfg.exists());
        assert_eq!(
            fs::read_to_string(&cfg).unwrap(),
            config::DEFAULT_CONFIG_TEMPLATE
        );
        assert_eq!(run.app.tabs.len(), 1);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &cfg));
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: false }
        ));
        assert!(!run.app.tab().code.read_only);
        assert!(run.app.error.is_none());

        run.app.open_tab(note.clone(), true);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 2);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &note));

        run.key(egui::Key::Comma, cmd);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 2);
        assert!(same_file(run.app.tab().doc.path().unwrap(), &cfg));

        let len = run.app.tab().doc.len();
        let valid_cfg = "[editor]\nreload = \"ask\"\n\n[keys]\nbold = \"Ctrl+L\"\n";
        run.app
            .tab_mut()
            .doc
            .apply(
                vec![inkmark_buffer::Edit::replace(0..len, valid_cfg)],
                Selection::caret(0),
                Selection::caret(valid_cfg.len()),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        run.key(egui::Key::S, cmd);
        run.wait_saves();
        assert!(!run.app.tab().doc.is_dirty());
        assert_eq!(run.app.settings.reload, config::ReloadMode::Ask);
        assert_eq!(
            run.app.keys.shortcut_text(inkmark_view::keys::Action::Bold),
            "Ctrl+L"
        );
        assert!(run.app.error.is_none());

        run.key(egui::Key::W, cmd);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 1);
        run.key(egui::Key::Comma, cmd);
        run.frame(vec![]);
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(text(&run.app), valid_cfg);

        let len = run.app.tab().doc.len();
        let bad_cfg = "[editor\nreload = \"ask\"\n";
        run.app
            .tab_mut()
            .doc
            .apply(
                vec![inkmark_buffer::Edit::replace(0..len, bad_cfg)],
                Selection::caret(0),
                Selection::caret(bad_cfg.len()),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        run.key(egui::Key::S, cmd);
        run.wait_saves();
        assert!(!run.app.tab().doc.is_dirty());
        let err = run.app.error.as_deref().unwrap_or("");
        assert!(
            err.contains("config.toml"),
            "expected config parse error, got: {err:?}"
        );
        assert_eq!(run.app.settings.reload, config::ReloadMode::Ask);
        assert_eq!(
            run.app.keys.shortcut_text(inkmark_view::keys::Action::Bold),
            "Ctrl+L"
        );
    }

    #[test]
    fn dirty_editable_plain_text_skips_auto_reload_and_ignores_markdown_formatting_chords() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("data.json");
        fs::write(&json, "{\"a\": 1}\n").unwrap();

        let mut run = Run::new(dir.path(), Some(json.clone()));
        let cmd = egui::Modifiers::COMMAND;
        let ctx = run.ctx.clone();
        run.app.focus_pane(&ctx, Pane::Code);
        run.frame(vec![]);

        run.key(egui::Key::B, cmd);
        run.frame(vec![]);
        assert_eq!(text(&run.app), "{\"a\": 1}\n");
        assert!(!run.app.tab().doc.is_dirty());

        run.frame(vec![egui::Event::Text(" ".into())]);
        assert!(run.app.tab().doc.is_dirty());
        let local_edit = text(&run.app);

        run.app.settings.reload = config::ReloadMode::Auto;
        fs::write(&json, "{\"a\": 2}\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        assert_eq!(text(&run.app), local_edit);
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));
    }

    #[test]
    fn dirty_rename_to_read_only_stays_saveable_recovers_and_locks_when_clean() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let json = dir.path().join("draft.json");
        let txt = dir.path().join("draft.txt");
        fs::write(&json, "{\"k\": 1}\n").unwrap();

        let mut run = Run::new(dir.path(), Some(json.clone()));
        let cmd = egui::Modifiers::COMMAND;
        let ctx = run.ctx.clone();
        run.app.focus_pane(&ctx, Pane::Code);
        run.frame(vec![]);
        run.frame(vec![egui::Event::Text("// ".into())]);
        assert!(run.app.tab().doc.is_dirty());

        let snapshot = run.app.snapshot_move(&json);
        fs::rename(&json, &txt).unwrap();
        run.app.moved(&json, &txt, &snapshot);
        run.frame(vec![]);

        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: false }
        ));
        assert!(!run.app.tab().code.read_only);
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);
        drop(run);

        let mut relaunched = Run::new(dir.path(), Some(txt.clone()));
        assert!(matches!(
            relaunched.app.tab().banner,
            Some(Banner::Recovery)
        ));
        relaunched.click_text("Restore");
        relaunched.frame(vec![]);
        assert_eq!(text(&relaunched.app), "// {\"k\": 1}\n");
        assert!(relaunched.app.tab().doc.is_dirty());
        assert!(!relaunched.app.tab().is_read_only());

        relaunched.key(egui::Key::S, cmd);
        relaunched.wait_saves();
        assert!(!relaunched.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&txt).unwrap(), "// {\"k\": 1}\n");
        assert!(matches!(
            relaunched.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert!(relaunched.app.tab().code.read_only);
    }

    #[test]
    fn save_as_across_markdown_editable_and_read_only_moves_keyboard_focus() {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("note.md");
        let json = dir.path().join("note.json");
        let txt = dir.path().join("note.txt");
        let md2 = dir.path().join("note2.md");
        fs::write(&md, "# Hello\n").unwrap();

        let mut run = Run::new(dir.path(), Some(md.clone()));
        run.app.mode = Mode::Live;
        let ctx = run.ctx.clone();
        run.app.focus_pane(&ctx, Pane::Live);
        run.frame(vec![]);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));

        run.app.save_as(json.clone());
        run.wait_saves();
        run.frame(vec![]);
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: false }
        ));
        assert!(run.app.tab().code.has_focus(&run.ctx));
        assert_eq!(run.app.mode, Mode::Live);

        run.app.save_as(txt.clone());
        run.wait_saves();
        assert!(matches!(
            run.app.tab().kind,
            TabKind::PlainText { read_only: true }
        ));
        assert!(run.app.tab().code.read_only);

        let snapshot = run.app.snapshot_move(&txt);
        fs::rename(&txt, &md2).unwrap();
        run.app.moved(&txt, &md2, &snapshot);
        run.frame(vec![]);
        run.frame(vec![]);
        assert!(matches!(run.app.tab().kind, TabKind::Markdown { .. }));
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
    }

    #[test]
    fn opening_multiple_files_on_startup_opens_pinned_tabs_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("saved.md");
        let first = dir.path().join("first.md");
        let second = dir.path().join("second.md");
        let json = dir.path().join("settings.json");
        let missing = dir.path().join("brand-new.md");
        fs::write(&saved, "# Saved\n").unwrap();
        fs::write(&first, "# First\n").unwrap();
        fs::write(&second, "# Second\n").unwrap();
        fs::write(&json, "{\"ok\": true}\n").unwrap();

        let mut seed = Run::new(dir.path(), Some(saved.clone()));
        seed.app.remember_session();
        drop(seed);

        let run = Run::new(
            dir.path(),
            vec![
                first.clone(),
                second.clone(),
                json.clone(),
                first.clone(),
                missing.clone(),
            ],
        );

        let open_paths: Vec<Option<&Path>> =
            run.app.tabs.iter().map(|tab| tab.doc.path()).collect();
        assert_eq!(
            open_paths,
            vec![
                Some(saved.as_path()),
                Some(first.as_path()),
                Some(second.as_path()),
                Some(json.as_path()),
                Some(missing.as_path()),
            ]
        );
        assert!(run.app.tabs.iter().all(|tab| !tab.preview));
        assert_eq!(run.app.tab().doc.path(), Some(first.as_path()));
        assert!(matches!(
            run.app.tabs[3].kind,
            TabKind::PlainText { read_only: false }
        ));
        assert!(run.app.error.is_none());
    }

    #[test]
    fn mdc_file_opens_as_markdown_with_live_pane() {
        let dir = tempfile::tempdir().unwrap();
        let rule = dir.path().join("style.mdc");
        fs::write(&rule, "# Rule\n\nUse **clear** names.\n").unwrap();

        let run = Run::new(dir.path(), Some(rule.clone()));
        assert_eq!(run.app.tab().doc.path(), Some(rule.as_path()));
        assert!(matches!(run.app.tab().kind, TabKind::Markdown { .. }));
        assert!(run.app.tab().live().is_some());
        assert!(!run.app.tab().is_plain_text());
    }

    #[test]
    fn sidebar_shows_agent_dot_folders_and_hides_git_without_show_all() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("repo");
        for name in [
            ".agent",
            ".agents",
            ".claude",
            ".codex",
            ".cursor",
            ".gemini",
            ".github",
            ".grok",
            ".opencode",
            ".windsurf",
        ] {
            fs::create_dir_all(workspace.join(name)).unwrap();
        }
        fs::create_dir_all(workspace.join(".cursor/rules")).unwrap();
        fs::create_dir_all(workspace.join(".git")).unwrap();
        fs::write(workspace.join(".agent/rules.md"), "# Agent\n").unwrap();
        fs::write(workspace.join(".agents/skills.md"), "# Agents\n").unwrap();
        fs::write(workspace.join(".claude/rules.md"), "# Claude\n").unwrap();
        fs::write(workspace.join(".codex/instructions.md"), "# Codex\n").unwrap();
        fs::write(workspace.join(".cursor/rules/style.mdc"), "# Cursor\n").unwrap();
        fs::write(workspace.join(".gemini/context.md"), "# Gemini\n").unwrap();
        fs::write(
            workspace.join(".github/copilot-instructions.md"),
            "# GitHub\n",
        )
        .unwrap();
        fs::write(workspace.join(".grok/prompt.md"), "# Grok\n").unwrap();
        fs::write(workspace.join(".opencode/agent.md"), "# OpenCode\n").unwrap();
        fs::write(workspace.join(".windsurf/rules.md"), "# Windsurf\n").unwrap();
        fs::write(workspace.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let mut run = Run::new(dir.path(), Some(workspace));
        run.app.sidebar.visible = true;
        run.frame(vec![]);
        let timeout = if std::env::var_os("LLVM_PROFILE_FILE").is_some() {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(5)
        };
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            run.frame(vec![]);
            if run.app.browser.row_count() == 10 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(!run.app.browser.show_all());
        assert_eq!(
            run.app.browser.row_names(),
            vec![
                ".agent".to_string(),
                ".agents".to_string(),
                ".claude".to_string(),
                ".codex".to_string(),
                ".cursor".to_string(),
                ".gemini".to_string(),
                ".github".to_string(),
                ".grok".to_string(),
                ".opencode".to_string(),
                ".windsurf".to_string(),
            ]
        );
    }

    #[test]
    fn multi_file_startup_handles_read_errors_error_dedup_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let bad_first = dir.path().join("bad-first.md");
        let bad_session = dir.path().join("bad-session.md");
        let good_second = dir.path().join("good-second.md");
        let good_third = dir.path().join("good-third.md");
        fs::write(&bad_first, [0xff, 0xfe, 0x00]).unwrap();
        fs::write(&bad_session, [0xff, 0xfe, 0x00]).unwrap();
        fs::write(&good_second, "# Second\n").unwrap();
        fs::write(&good_third, "# Third\n").unwrap();

        let mut draft = Run::new(dir.path(), None);
        draft.settle();
        draft.frame(vec![egui::Event::Text("unsaved draft".into())]);
        draft.app.flush_recovery_now();
        drop(draft);

        session_tabs::save(
            &dir.path().join("tabs"),
            &session_tabs::Session {
                active: 0,
                tabs: vec![
                    session_tabs::StoredTab {
                        path: bad_first.clone(),
                        preview: false,
                        caret: 0,
                        scroll_line: 0,
                        scroll_frac: 0.0,
                    },
                    session_tabs::StoredTab {
                        path: bad_session.clone(),
                        preview: false,
                        caret: 0,
                        scroll_line: 0,
                        scroll_frac: 0.0,
                    },
                ],
            },
        )
        .unwrap();

        let run = Run::new(
            dir.path(),
            vec![bad_first.clone(), good_second.clone(), good_third.clone()],
        );

        assert_eq!(run.app.tab().doc.path(), Some(good_second.as_path()));
        let paths: Vec<Option<&Path>> = run.app.tabs.iter().map(|tab| tab.doc.path()).collect();
        assert!(paths.contains(&Some(good_second.as_path())));
        assert!(paths.contains(&Some(good_third.as_path())));
        assert!(run.app.tabs.iter().any(|tab| tab.recovery.is_some()));

        let err = run.app.error.as_deref().expect("startup errors reported");
        let bad_first_name = bad_first.display().to_string();
        let bad_session_name = bad_session.display().to_string();
        assert_eq!(err.matches(&bad_first_name).count(), 1);
        assert_eq!(err.matches(&bad_session_name).count(), 1);
    }

    #[test]
    fn source_files_open_read_only_with_syntax_language_and_binary_nul_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let rs_file = dir.path().join("lib.rs");
        let toml_file = dir.path().join("Cargo.toml");
        let nul_file = dir.path().join("blob.dat");
        fs::write(&rs_file, "pub fn hi() -> usize { 1 }\n").unwrap();
        fs::write(&toml_file, "[package]\nname = \"demo\"\n").unwrap();
        fs::write(&nul_file, b"hello\0world").unwrap();

        let mut run = Run::new(dir.path(), vec![rs_file.clone(), toml_file.clone()]);
        assert_eq!(run.app.tabs.len(), 2);

        // First tab: .rs opens read-only with Rust syntax highlighting.
        assert!(matches!(
            run.app.tabs[0].kind,
            TabKind::PlainText { read_only: true }
        ));
        assert_eq!(
            run.app.tabs[0].code.syntax_language,
            Some(inkmark_view::syntax::Language::Rust)
        );

        // Second tab: .toml stays editable with TOML syntax highlighting.
        assert!(matches!(
            run.app.tabs[1].kind,
            TabKind::PlainText { read_only: false }
        ));
        assert_eq!(
            run.app.tabs[1].code.syntax_language,
            Some(inkmark_view::syntax::Language::Toml)
        );

        // Binary file with NUL byte is rejected cleanly without opening a tab.
        let err = run.app.open_tab_checked(nul_file, true).unwrap_err();
        assert!(matches!(err, OpenError::Binary { offset: 5 }));
        assert_eq!(run.app.tabs.len(), 2);
    }

    #[test]
    fn parse_args_handles_export_html_pdf_and_errors() {
        let parse = |args: &[&str]| parse_args(args.iter().map(std::ffi::OsString::from));

        assert_eq!(
            parse(&["--export-html", "doc.md"]),
            Ok(Command::Export {
                format: ExportFormat::Html,
                input: PathBuf::from("doc.md"),
                output: None,
            })
        );
        assert_eq!(
            parse(&["--export-html=doc.md", "-o", "out.html"]),
            Ok(Command::Export {
                format: ExportFormat::Html,
                input: PathBuf::from("doc.md"),
                output: Some(PathBuf::from("out.html")),
            })
        );
        assert_eq!(
            parse(&["--export-html", "-", "--output=-"]),
            Ok(Command::Export {
                format: ExportFormat::Html,
                input: PathBuf::from("-"),
                output: Some(PathBuf::from("-")),
            })
        );
        assert_eq!(
            parse(&["--export-pdf", "doc.md"]),
            Ok(Command::Export {
                format: ExportFormat::Pdf,
                input: PathBuf::from("doc.md"),
                output: None,
            })
        );
        assert_eq!(
            parse(&["--export-pdf=doc.md", "-o", "out.pdf"]),
            Ok(Command::Export {
                format: ExportFormat::Pdf,
                input: PathBuf::from("doc.md"),
                output: Some(PathBuf::from("out.pdf")),
            })
        );
        assert_eq!(
            parse(&["--export-pdf", "-", "--output=-"]),
            Ok(Command::Export {
                format: ExportFormat::Pdf,
                input: PathBuf::from("-"),
                output: Some(PathBuf::from("-")),
            })
        );
        assert_eq!(
            parse(&["-o", "out.html"]).unwrap_err(),
            "-o/--output requires --export-html or --export-pdf"
        );
        assert!(parse(&["--export-html"]).is_err());
        assert!(parse(&["--export-html", "-o", "out.html"]).is_err());
        assert!(parse(&["--export-html", "a.md", "b.md"]).is_err());
        assert!(parse(&["--export-html", "a.md", "-o"]).is_err());
        assert!(parse(&["--export-html", "a.md", "-o", "--help"]).is_err());
        assert!(parse(&["--export-pdf"]).is_err());
        assert!(parse(&["--export-pdf="]).is_err());
        assert!(parse(&["--export-pdf", "-o", "out.pdf"]).is_err());
        assert!(parse(&["--export-pdf", "a.md", "b.md"]).is_err());
        assert!(parse(&["--export-pdf", "a.md", "--export-pdf", "b.md"]).is_err());
        assert!(parse(&["--export-html", "a.md", "--export-pdf", "b.md"]).is_err());
        assert!(parse(&["--export-pdf=a.md", "--export-html=b.md"]).is_err());
    }

    #[test]
    fn cli_export_html_writes_standalone_file_and_rejects_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let png_path = dir.path().join("dot.png");
        // Valid 1x1 RGBA PNG.
        const ONE_BY_ONE_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99,
            0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        fs::write(&png_path, ONE_BY_ONE_PNG).unwrap();

        let md_path = dir.path().join("note.md");
        fs::write(
            &md_path,
            "# Report\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n$x^2$\n\n![dot](dot.png)\n",
        )
        .unwrap();
        let out_path = dir.path().join("note.html");

        run_cli_export(ExportFormat::Html, &md_path, Some(&out_path)).unwrap();
        let html = fs::read_to_string(&out_path).unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<title>Report</title>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("<svg"));
        assert!(html.contains("data:image/png;base64,"));
        assert!(html.contains("@media print"));

        // Refuses to overwrite the input file in place.
        let err = run_cli_export(ExportFormat::Html, &md_path, Some(&md_path)).unwrap_err();
        assert!(err.contains("refusing to overwrite input"), "{err}");

        // Rejects non-regular files such as /dev/zero.
        let err = run_cli_export(ExportFormat::Html, Path::new("/dev/zero"), Some(&out_path))
            .unwrap_err();
        assert!(!err.is_empty());

        // Preserves 0o600 permissions and follows symlinks via write_atomic.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let priv_path = dir.path().join("priv.html");
            fs::write(&priv_path, "old").unwrap();
            fs::set_permissions(&priv_path, fs::Permissions::from_mode(0o600)).unwrap();
            run_cli_export(ExportFormat::Html, &md_path, Some(&priv_path)).unwrap();
            let mode = fs::metadata(&priv_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let real_path = dir.path().join("real.html");
            let link_path = dir.path().join("link.html");
            fs::write(&real_path, "old").unwrap();
            std::os::unix::fs::symlink(&real_path, &link_path).unwrap();
            run_cli_export(ExportFormat::Html, &md_path, Some(&link_path)).unwrap();
            assert!(
                fs::symlink_metadata(&link_path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                fs::read_to_string(&real_path)
                    .unwrap()
                    .starts_with("<!DOCTYPE html>")
            );
        }

        let bad = dir.path().join("bad.md");
        fs::write(&bad, [0xff, 0xfe, 0x00]).unwrap();
        let err = run_cli_export(ExportFormat::Html, &bad, Some(&out_path)).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
    }

    #[test]
    fn cli_export_pdf_writes_valid_pdf_and_enforces_safety_guards() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("report.md");
        fs::write(
            &md_path,
            "# Report\n\nParagraph with **bold** and $a^2 + b^2 = c^2$.\n",
        )
        .unwrap();
        let out_path = dir.path().join("report.pdf");

        run_cli_export(ExportFormat::Pdf, &md_path, Some(&out_path)).unwrap();
        let pdf = fs::read(&out_path).unwrap();
        assert!(pdf.starts_with(b"%PDF-"), "missing PDF header");
        assert!(pdf.len() > 512, "PDF unexpectedly small: {}", pdf.len());

        let err = run_cli_export(ExportFormat::Pdf, &md_path, Some(&md_path)).unwrap_err();
        assert!(err.contains("refusing to overwrite input"), "{err}");

        #[cfg(unix)]
        {
            let sym_path = dir.path().join("report-sym.md");
            std::os::unix::fs::symlink(&md_path, &sym_path).unwrap();
            let err = run_cli_export(ExportFormat::Pdf, &md_path, Some(&sym_path)).unwrap_err();
            assert!(err.contains("refusing to overwrite input"), "{err}");

            let hard_path = dir.path().join("report-hard.md");
            fs::hard_link(&md_path, &hard_path).unwrap();
            let err = run_cli_export(ExportFormat::Pdf, &md_path, Some(&hard_path)).unwrap_err();
            assert!(err.contains("refusing to overwrite input"), "{err}");
        }

        let err =
            run_cli_export(ExportFormat::Pdf, Path::new("/dev/zero"), Some(&out_path)).unwrap_err();
        assert!(!err.is_empty());

        let bad = dir.path().join("bad.md");
        fs::write(&bad, [0xff, 0xfe, 0x00]).unwrap();
        let err = run_cli_export(ExportFormat::Pdf, &bad, Some(&out_path)).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
    }

    #[test]
    fn gui_copy_as_html_export_html_and_export_pdf_actions() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("hello.md");
        let txt_path = dir.path().join("plain.txt");
        fs::write(&md_path, "# Hello\n\nSome **bold** text.\n").unwrap();
        fs::write(&txt_path, "plain text\n").unwrap();

        let mut run = Run::new(dir.path(), vec![md_path.clone(), txt_path.clone()]);
        let (kinds_tx, kinds_rx) = mpsc::channel();
        run.app.dialog_hook = Some(kinds_tx);

        let ctx = run.ctx.clone();
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            run.app.run_app_action(ui.ctx(), Action::CopyHtml);
        });
        let copied: Vec<String> = out
            .platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(copied.len(), 1);
        assert!(copied[0].contains("<h1 id=\"hello\">Hello</h1>"));
        assert!(copied[0].contains("<strong>bold</strong>"));
        assert!(!copied[0].contains("<!DOCTYPE"));
        assert_eq!(hint(&run.app), "Copied HTML");

        let md_tab_id = run.app.tab().id;
        run.app.run_app_action(&ctx, Action::ExportHtml);
        assert_eq!(
            kinds_rx.try_recv().unwrap(),
            DialogKind::ExportHtml {
                tab_id: md_tab_id,
                default_name: "hello.html".to_owned(),
            }
        );

        let dest = dir.path().join("exported.html");
        run.app.finish_export_html(md_tab_id, dest.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while run.app.export_task.is_some() {
            assert!(Instant::now() < deadline, "background export timed out");
            run.app.poll_export(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        let written = fs::read_to_string(&dest).unwrap();
        assert!(written.starts_with("<!DOCTYPE html>"));
        assert!(written.contains("<h1 id=\"hello\">Hello</h1>"));
        assert_eq!(hint(&run.app), "Exported exported.html");

        run.app.run_app_action(&ctx, Action::ExportPdf);
        assert_eq!(
            kinds_rx.try_recv().unwrap(),
            DialogKind::ExportPdf {
                tab_id: md_tab_id,
                default_name: "hello.pdf".to_owned(),
                open_after: false,
            }
        );

        let pdf_dest = dir.path().join("exported.pdf");
        run.app
            .finish_export_pdf(md_tab_id, pdf_dest.clone(), false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while run.app.export_task.is_some() {
            assert!(Instant::now() < deadline, "background PDF export timed out");
            run.app.poll_export(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        let pdf_bytes = fs::read(&pdf_dest).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"), "missing PDF header");
        assert!(!pdf_bytes.is_empty());
        assert_eq!(hint(&run.app), "Exported exported.pdf");
        assert!(
            run.app.opened_urls.is_empty(),
            "normal Export PDF must not open external viewer"
        );

        run.app.activate(1);
        run.app.run_app_action(&ctx, Action::CopyHtml);
        assert_eq!(hint(&run.app), "HTML export is for Markdown files");
        run.app.run_app_action(&ctx, Action::ExportHtml);
        assert!(kinds_rx.try_recv().is_err());
        assert_eq!(hint(&run.app), "HTML export is for Markdown files");
        run.app.run_app_action(&ctx, Action::ExportPdf);
        assert!(kinds_rx.try_recv().is_err());
        assert_eq!(hint(&run.app), "PDF export is for Markdown files");
    }

    #[test]
    fn gui_export_refuses_open_tab_overwrite_and_concurrent_export() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("source.md");
        let other_path = dir.path().join("other.txt");
        let md_orig = "# Source\n\nKeep me safe.\n";
        let other_orig = "other file contents\n";
        fs::write(&md_path, md_orig).unwrap();
        fs::write(&other_path, other_orig).unwrap();

        let mut run = Run::new(dir.path(), vec![md_path.clone(), other_path.clone()]);
        let md_tab_id = run.app.tab().id;

        // Refuses overwriting the exporting tab's own source file.
        run.app.finish_export_pdf(md_tab_id, md_path.clone(), false);
        assert!(run.app.export_task.is_none());
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("refusing to overwrite")),
            "expected overwrite error, got {:?}",
            run.app.error
        );
        assert_eq!(fs::read_to_string(&md_path).unwrap(), md_orig);

        // Refuses overwriting another open tab's file.
        run.app.error = None;
        run.app
            .finish_export_pdf(md_tab_id, other_path.clone(), false);
        assert!(run.app.export_task.is_none());
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("refusing to overwrite")),
            "expected overwrite error for other tab, got {:?}",
            run.app.error
        );
        assert_eq!(fs::read_to_string(&other_path).unwrap(), other_orig);

        // Same guard for HTML export.
        run.app.error = None;
        run.app.finish_export_html(md_tab_id, md_path.clone());
        assert!(run.app.export_task.is_none());
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("refusing to overwrite")),
            "expected overwrite error for HTML export, got {:?}",
            run.app.error
        );
        assert_eq!(fs::read_to_string(&md_path).unwrap(), md_orig);

        // Refuses starting a second export while one is already running.
        let (_tx, rx) = mpsc::channel();
        run.app.export_task = Some(rx);
        run.app.begin_export_pdf();
        assert_eq!(hint(&run.app), "Export already running");
        let dest = dir.path().join("second.pdf");
        run.app.finish_export_pdf(md_tab_id, dest.clone(), false);
        assert_eq!(hint(&run.app), "Export already running");
        assert!(!dest.exists());
    }

    #[test]
    fn status_bar_export_menu_only_shows_on_markdown_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("doc.md");
        let txt_path = dir.path().join("notes.txt");
        fs::write(&md_path, "# Doc\n").unwrap();
        fs::write(&txt_path, "just text\n").unwrap();

        let mut run = Run::new(dir.path(), vec![md_path, txt_path]);
        run.frame(vec![]);
        assert!(
            run.text_rect("Export").is_some(),
            "Export menu should show on Markdown tab"
        );

        run.app.activate(1);
        run.frame(vec![]);
        assert!(
            run.text_rect("Export").is_none(),
            "Export menu should be hidden on plain-text tab"
        );
    }

    #[test]
    fn ctrl_p_prints_markdown_handles_outcomes_and_guards_plain_text_and_concurrency() {
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("report.md");
        let txt_path = dir.path().join("notes.txt");
        fs::write(&md_path, "# Quarterly\n\nBody.\n").unwrap();
        fs::write(&txt_path, "plain\n").unwrap();

        let mut run = Run::new(dir.path(), vec![md_path.clone(), txt_path]);
        let md_tab_id = run.app.tab().id;

        let seen: Arc<Mutex<Vec<print::PrintJob>>> = Arc::new(Mutex::new(Vec::new()));
        let next_outcome: Arc<Mutex<print::PrintOutcome>> =
            Arc::new(Mutex::new(print::PrintOutcome::Printed));

        let seen_hook = Arc::clone(&seen);
        let outcome_hook = Arc::clone(&next_outcome);
        run.app.print_hook = Some(Arc::new(move |job: &print::PrintJob| {
            seen_hook.lock().unwrap().push(job.clone());
            outcome_hook.lock().unwrap().clone()
        }));

        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        assert_eq!(hint(&run.app), "Sent to printer");
        assert!(run.app.error.is_none());
        assert!(run.app.print_fallback.is_none());
        {
            let jobs = seen.lock().unwrap();
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].tab_id, md_tab_id);
            assert_eq!(jobs[0].title, "Print report.md");
            assert_eq!(jobs[0].output_basename.as_deref(), Some("report"));
            assert_eq!(jobs[0].markdown, "# Quarterly\n\nBody.\n");
            assert_eq!(jobs[0].base_dir.as_deref(), Some(dir.path()));
            assert_eq!(jobs[0].fallback_title.as_deref(), Some("report"));
        }

        run.app.hint = None;
        *next_outcome.lock().unwrap() = print::PrintOutcome::Cancelled;
        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        assert_eq!(hint(&run.app), "");
        assert!(run.app.error.is_none());
        assert!(run.app.print_fallback.is_none());

        *next_outcome.lock().unwrap() = print::PrintOutcome::Failed("CUPS offline".to_owned());
        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        assert_eq!(run.app.error.as_deref(), Some("CUPS offline"));
        run.app.error = None;

        let (_tx, rx) = mpsc::channel();
        run.app.print_task = Some(rx);
        run.app.begin_print();
        assert_eq!(hint(&run.app), "Print already in progress");
        run.app.print_task = None;

        run.app.activate(1);
        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        assert_eq!(hint(&run.app), "Printing is for Markdown files");
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn status_bar_export_menu_lists_print_on_markdown_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("doc.md");
        fs::write(&md_path, "# Doc\n").unwrap();

        let mut run = Run::new(dir.path(), vec![md_path]);
        run.frame(vec![]);
        run.click_text("Export");
        run.frame(vec![]);
        assert!(
            run.text_rect("Print…").is_some(),
            "Export menu should list Print… on Markdown tabs"
        );
    }

    #[test]
    fn print_no_backend_banner_offers_pdf_export_and_opens_viewer_or_dismisses() {
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("guide.md");
        fs::write(&md_path, "# Guide\n\nFallback test.\n").unwrap();

        let mut run = Run::new(dir.path(), vec![md_path]);
        let md_tab_id = run.app.tab().id;
        let (kinds_tx, kinds_rx) = mpsc::channel();
        run.app.dialog_hook = Some(kinds_tx);
        run.app.print_hook = Some(Arc::new(|_| print::PrintOutcome::NoBackend {
            detail: "org.freedesktop.DBus.Error.ServiceUnknown".to_owned(),
        }));

        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!(run.app.print_fallback.is_some());
        assert!(run.text_rect("Export PDF…").is_some());
        assert!(run.text_rect("Dismiss").is_some());

        run.click_text("Dismiss");
        run.frame(vec![]);
        assert!(run.app.print_fallback.is_none());
        assert!(kinds_rx.try_recv().is_err());

        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!(run.app.print_fallback.is_some());
        run.click_text("Export PDF…");
        run.frame(vec![]);
        assert!(run.app.print_fallback.is_none());
        assert_eq!(
            kinds_rx.try_recv().unwrap(),
            DialogKind::ExportPdf {
                tab_id: md_tab_id,
                default_name: "guide.pdf".to_owned(),
                open_after: true,
            }
        );

        let pdf_dest = dir.path().join("guide-fallback.pdf");
        run.app.finish_export_pdf(md_tab_id, pdf_dest.clone(), true);
        let result = run
            .app
            .export_task
            .take()
            .expect("background export task started")
            .recv()
            .expect("background export completed");
        let (tx, rx) = mpsc::channel();
        tx.send(result).unwrap();
        run.app.export_task = Some(rx);
        let ctx = run.ctx.clone();
        run.app.poll_export(&ctx);

        let pdf_bytes = fs::read(&pdf_dest).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"), "missing PDF header");
        assert_eq!(hint(&run.app), "Exported guide-fallback.pdf");
        let expected_open = normalized_path(&pdf_dest).to_string_lossy().into_owned();
        assert_eq!(run.app.opened_urls, vec![expected_open]);

        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        run.app.close_tab(0);
        assert!(run.app.tabs.is_empty());
        run.frame(vec![]);
        assert!(run.app.print_fallback.is_some());
        assert!(run.text_rect("Dismiss").is_some());
        run.click_text("Dismiss");
        run.frame(vec![]);
        assert!(run.app.print_fallback.is_none());
    }

    #[test]
    fn zoom_shortcuts_scale_clamp_and_reset_zoom_factor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        fs::write(&path, "# Hello\n\nSome text.\n").unwrap();

        let mut run = Run::new(dir.path(), vec![path]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-5);

        // Ctrl+= zooms in to 110%.
        run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.1).abs() < 1e-4);
        assert_eq!(hint(&run.app), "Zoom 110%");

        // Ctrl++ (unshifted Key::Plus) zooms in to 120%.
        run.key(egui::Key::Plus, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.2).abs() < 1e-4);
        assert_eq!(hint(&run.app), "Zoom 120%");

        // US-layout Ctrl+Shift+= arrives as Key::Plus with CTRL | COMMAND | SHIFT.
        run.key(
            egui::Key::Plus,
            egui::Modifiers::COMMAND
                .plus(egui::Modifiers::CTRL)
                .plus(egui::Modifiers::SHIFT),
        );
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.3).abs() < 1e-4);

        // Explicit Ctrl+Shift+= (Key::Equals with Shift) zooms in to 140%.
        run.key(
            egui::Key::Equals,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        );
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.4).abs() < 1e-4);

        // Ctrl+- zooms out to 130%.
        run.key(egui::Key::Minus, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.3).abs() < 1e-4);
        assert_eq!(hint(&run.app), "Zoom 130%");

        // Ctrl+0 resets to 100%.
        run.key(egui::Key::Num0, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-4);
        assert_eq!(hint(&run.app), "Zoom 100%");

        // Repeated zoom-in clamps at 300%.
        for _ in 0..30 {
            run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
        }
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - layout::ZOOM_MAX).abs() < 1e-4);

        // Repeated zoom-out clamps at 50%.
        for _ in 0..40 {
            run.key(egui::Key::Minus, egui::Modifiers::COMMAND);
        }
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - layout::ZOOM_MIN).abs() < 1e-4);
    }

    #[test]
    fn zoom_shortcuts_respect_custom_keybindings_and_unbind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        fs::write(&path, "# Custom zoom keys\n").unwrap();
        let config = dir.path().join("config.toml");
        fs::write(
            &config,
            "[keys]\ninsert_row_above = []\nzoom_in = \"Ctrl+Alt+Up\"\nzoom_out = []\n",
        )
        .unwrap();

        let mut run = Run::new(dir.path(), vec![path]);
        run.app.apply_settings_from(Some(&config), |_| None);
        assert!(
            run.app.settings_error.is_none(),
            "{:?}",
            run.app.settings_error
        );

        // Old Ctrl+= and Ctrl+- must not trigger egui's built-in zoom either.
        run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-5);
        run.key(egui::Key::Minus, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-5);

        // Rebound Ctrl+Alt+Up zooms in.
        run.key(
            egui::Key::ArrowUp,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::ALT),
        );
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.1).abs() < 1e-4);
    }

    #[test]
    fn ctrl_scroll_and_pinch_zoom_without_scrolling_panes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.md");
        let text: String = (0..300)
            .map(|i| format!("line {i} with enough words to fill the document\n"))
            .collect();
        fs::write(&path, &text).unwrap();

        let mut run = Run::new(dir.path(), vec![path]);
        run.app.sidebar.visible = false;
        run.app.layout.outline_visible = false;
        run.frame(vec![]);

        // Scroll down first so both panes are away from line 0.
        let start = inkmark_view::ScrollPos {
            line: 40,
            frac: 0.0,
        };
        run.app.tab_mut().code.set_scroll_pos(start);
        {
            let tab = run.app.tab_mut();
            let doc = &tab.doc;
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(doc, parse.output(), start);
            }
        }
        run.frame(vec![]);
        let code_before = run.app.tab().code.scroll_pos().line;
        let live_before = run
            .app
            .tab()
            .live()
            .unwrap()
            .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
            .line;

        // Ctrl+scroll (Line unit) over code pane zooms in without scrolling.
        run.frame(vec![
            egui::Event::PointerMoved(egui::pos2(120.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 2.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::COMMAND.plus(egui::Modifiers::CTRL),
            },
        ]);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.2).abs() < 1e-4);
        assert_eq!(run.app.tab().code.scroll_pos().line, code_before);
        assert_eq!(
            run.app
                .tab()
                .live()
                .unwrap()
                .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
                .line,
            live_before
        );

        // Ctrl+scroll (Point unit) over live pane zooms out without scrolling.
        let zoom_after_line = run.ctx.zoom_factor();
        run.frame(vec![
            egui::Event::PointerMoved(egui::pos2(750.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -40.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::CTRL,
            },
        ]);
        run.frame(vec![]);
        assert!(run.ctx.zoom_factor() < zoom_after_line);
        assert_eq!(run.app.tab().code.scroll_pos().line, code_before);
        assert_eq!(
            run.app
                .tab()
                .live()
                .unwrap()
                .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
                .line,
            live_before
        );

        // Trackpad pinch (Event::Zoom) zooms in without scrolling.
        let zoom_before_pinch = run.ctx.zoom_factor();
        run.frame(vec![egui::Event::Zoom(1.25)]);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - zoom_before_pinch * 1.25).abs() < 1e-3);
        assert_eq!(run.app.tab().code.scroll_pos().line, code_before);
        assert_eq!(
            run.app
                .tab()
                .live()
                .unwrap()
                .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
                .line,
            live_before
        );
    }

    #[test]
    fn zoom_works_with_no_open_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("only.md");
        fs::write(&path, "# Only\n").unwrap();

        let mut run = Run::new(dir.path(), vec![path]);
        run.key(egui::Key::W, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!(run.app.tabs.is_empty());

        run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.1).abs() < 1e-4);

        run.key(egui::Key::Minus, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-4);

        run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
        run.key(egui::Key::Num0, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn zoom_persists_in_layout_and_restores_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        fs::write(&path, "# Persist\n").unwrap();

        {
            let mut run = Run::new(dir.path(), vec![path.clone()]);
            run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
            run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
            run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
            run.frame(vec![]);
            assert!((run.ctx.zoom_factor() - 1.3).abs() < 1e-4);
        }

        let reopened = Run::new(dir.path(), vec![path]);
        assert!((reopened.app.layout.zoom - 1.3).abs() < 1e-4);
        assert!((reopened.ctx.zoom_factor() - 1.3).abs() < 1e-4);
    }

    #[test]
    fn zoom_preserves_split_scroll_position_and_renders_across_full_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.md");
        let text: String = (0..250)
            .map(|i| format!("## Heading {i}\n\nParagraph {i} with **bold** and `code`.\n\n"))
            .collect();
        fs::write(&path, &text).unwrap();

        let mut run = Run::new(dir.path(), vec![path]);
        run.app.mode = Mode::Split;
        let target = inkmark_view::ScrollPos {
            line: 120,
            frac: 0.0,
        };
        run.app.tab_mut().code.set_scroll_pos(target);
        {
            let tab = run.app.tab_mut();
            let doc = &tab.doc;
            if let TabKind::Markdown { parse, live } = &mut tab.kind {
                live.set_scroll_pos(doc, parse.output(), target);
            }
        }
        run.frame(vec![]);

        // Sweep from 50% up to 300% and back to 100% in split view with minimaps on.
        for _ in 0..5 {
            run.key(egui::Key::Minus, egui::Modifiers::COMMAND);
            run.frame(vec![]);
        }
        assert!((run.ctx.zoom_factor() - layout::ZOOM_MIN).abs() < 1e-4);
        for _ in 0..25 {
            run.key(egui::Key::Equals, egui::Modifiers::COMMAND);
            run.frame(vec![]);
        }
        assert!((run.ctx.zoom_factor() - layout::ZOOM_MAX).abs() < 1e-4);
        run.key(egui::Key::Num0, egui::Modifiers::COMMAND);
        run.frame(vec![]);
        assert!((run.ctx.zoom_factor() - 1.0).abs() < 1e-4);

        let code_after = run.app.tab().code.scroll_pos().line;
        let live_after = run
            .app
            .tab()
            .live()
            .unwrap()
            .scroll_pos(&run.app.tab().doc, run.app.tab().parse().unwrap().output())
            .line;
        assert_eq!(code_after, target.line);
        assert_eq!(live_after, target.line);
    }

    #[test]
    fn restored_zoom_preserves_first_frame_screen_rect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        fs::write(&path, "# First frame rect\n").unwrap();
        fs::write(dir.path().join("layout"), "split\n1\n1\n0.5\n200\n1\n1.3\n").unwrap();

        let ctx = egui::Context::default();
        let recent = recent::Recent::from_store(Some(dir.path().join("recent")));
        let mut app = App::with_recent(&ctx, vec![path], recent);
        assert!((ctx.zoom_factor() - 1.3).abs() < 1e-4);

        let expected_rect = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1000.0, 700.0));
        let input = egui::RawInput {
            screen_rect: Some(expected_rect),
            time: Some(1.0 / 60.0),
            ..Default::default()
        };
        let mut first_rect = egui::Rect::NOTHING;
        let mut first_ppp = 0.0;
        let mut out = ctx.run_ui(input, |ui| {
            first_rect = ui.ctx().content_rect();
            first_ppp = ui.ctx().pixels_per_point();
            app.frame(ui);
        });
        out.textures_delta.clear();
        assert_eq!(first_rect, expected_rect);
        assert!((first_ppp - 1.3).abs() < 1e-4);
    }

    #[test]
    fn zoom_gesture_saves_are_debounced_and_flushed_on_end_quiet_or_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        fs::write(&path, "# Debounced zoom\n").unwrap();
        let layout_path = dir.path().join("layout");

        let mut run = Run::new(dir.path(), vec![path]);
        assert!(!layout_path.exists());

        // Continuous Ctrl+scroll Move frames zoom in memory without writing disk yet.
        for _ in 0..3 {
            run.frame(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 20.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::COMMAND.plus(egui::Modifiers::CTRL),
            }]);
        }
        assert!(run.app.zoom_save_due.is_some());
        assert!(!layout_path.exists());
        let zoomed = run.app.layout.zoom;
        assert!(zoomed > 1.0);

        // TouchPhase::End flushes the pending gesture save immediately.
        run.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::Vec2::ZERO,
            phase: egui::TouchPhase::End,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::COMMAND.plus(egui::Modifiers::CTRL),
        }]);
        assert!(run.app.zoom_save_due.is_none());
        let saved = layout::Layout::load(Some(layout_path.clone()));
        assert!((saved.zoom - zoomed).abs() < 1e-4);

        // Pinch defers writing until the quiet period expires.
        run.frame(vec![egui::Event::Zoom(1.2)]);
        assert!(run.app.zoom_save_due.is_some());
        let pinched = run.app.layout.zoom;
        let before_due = layout::Layout::load(Some(layout_path.clone()));
        assert!((before_due.zoom - zoomed).abs() < 1e-4);

        let due = run.app.zoom_save_due.unwrap();
        run.app.flush_zoom_save_at(&run.ctx, due);
        assert!(run.app.zoom_save_due.is_none());
        let after_due = layout::Layout::load(Some(layout_path.clone()));
        assert!((after_due.zoom - pinched).abs() < 1e-4);

        // Keyboard zoom saves immediately without waiting.
        run.key(egui::Key::Num0, egui::Modifiers::COMMAND);
        assert!(run.app.zoom_save_due.is_none());
        let after_reset = layout::Layout::load(Some(layout_path.clone()));
        assert!((after_reset.zoom - 1.0).abs() < 1e-4);

        // Closing the window flushes a pending gesture save.
        run.frame(vec![egui::Event::Zoom(1.5)]);
        assert!(run.app.zoom_save_due.is_some());
        let before_close = layout::Layout::load(Some(layout_path.clone()));
        assert!((before_close.zoom - 1.0).abs() < 1e-4);
        run.close_window();
        assert!(run.app.zoom_save_due.is_none());
        let after_close = layout::Layout::load(Some(layout_path));
        assert!((after_close.zoom - 1.5).abs() < 1e-4);
    }

    #[test]
    fn theme_config_reloads_on_save_and_disk_poll() {
        use inkmark_view::theme::{self, BundledTheme, Theme};

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("xdg").join("inkmark").join("config.toml");
        let custom_palette = dir.path().join("xdg").join("inkmark").join("custom.toml");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::write(
            &custom_palette,
            "mode = \"dark\"\nbackground = \"#123456\"\nforeground = \"#e0e6ed\"\n",
        )
        .unwrap();

        let mut run = Run::new(dir.path(), None);
        run.app.font_files = vec![Some(cfg.clone())];
        assert_eq!(*theme::current(&run.ctx), Theme::dark());

        let cmd = egui::Modifiers::COMMAND;
        run.key(egui::Key::Comma, cmd);
        run.frame(vec![]);
        let write_config_tab = |run: &mut Run, body: &str| {
            let len = run.app.tab().doc.len();
            run.app
                .tab_mut()
                .doc
                .apply(
                    vec![inkmark_buffer::Edit::replace(0..len, body)],
                    Selection::caret(0),
                    Selection::caret(body.len()),
                    inkmark_buffer::EditKind::Other,
                )
                .unwrap();
            run.key(egui::Key::S, cmd);
            run.wait_saves();
        };

        write_config_tab(&mut run, "[theme]\nname = \"tokyo-night\"\n");
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), BundledTheme::TokyoNight.theme());

        write_config_tab(&mut run, "[theme]\npath = \"custom.toml\"\n");
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(
            theme::current(&run.ctx).background,
            egui::Color32::from_hex("#123456").unwrap()
        );

        write_config_tab(&mut run, "[theme]\nname = \"light\"\n");
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), Theme::light());

        write_config_tab(&mut run, "[theme]\nname = \"dark\"\n");
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), Theme::dark());

        fs::write(&cfg, "[theme]\nname = \"catppuccin-latte\"\n").unwrap();
        run.app.font_stamps = vec![Some(std::time::SystemTime::UNIX_EPOCH)];
        run.check_disk_now();
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(
            *theme::current(&run.ctx),
            BundledTheme::CatppuccinLatte.theme()
        );

        fs::write(&cfg, "[theme]\nname = \"auto\"\n").unwrap();
        run.app.font_stamps = vec![Some(std::time::SystemTime::UNIX_EPOCH)];
        run.check_disk_now();
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), Theme::dark());

        fs::write(&cfg, "[theme]\nname = \"nord\"\n").unwrap();
        run.app.font_stamps = vec![Some(std::time::SystemTime::UNIX_EPOCH)];
        run.check_disk_now();
        assert_eq!(*theme::current(&run.ctx), BundledTheme::Nord.theme());

        fs::remove_file(&cfg).unwrap();
        run.app.font_stamps = vec![Some(std::time::SystemTime::UNIX_EPOCH)];
        run.check_disk_now();
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), Theme::dark());
    }

    #[test]
    fn theme_config_errors_warn_fallback_keep_other_settings_and_clear_on_fix() {
        use inkmark_view::theme::{self, BundledTheme, Theme};

        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        fs::write(&note, "# Hello\n").unwrap();
        let cfg = dir.path().join("config.toml");

        let mut run = Run::new(dir.path(), Some(note));

        fs::write(&cfg, "[theme]\nname = \"nord\"\n").unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), BundledTheme::Nord.theme());

        fs::write(
            &cfg,
            "[theme]\nname = \"nonexistent\"\n\n[font]\ntext_size = 22\n\n[editor]\nreload = \"ask\"\n",
        )
        .unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert_eq!(*theme::current(&run.ctx), Theme::dark());
        assert_eq!(run.app.tab().live().unwrap().font_size, 22.0);
        assert_eq!(run.app.settings.reload, config::ReloadMode::Ask);
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("nonexistent")),
            "{:?}",
            run.app.error
        );

        fs::write(
            &cfg,
            "[theme]\nname = \"gruvbox-dark\"\n[font]\ntext_size = 22\n",
        )
        .unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), BundledTheme::GruvboxDark.theme());

        fs::write(&cfg, "[theme]\npath = \"missing-palette.toml\"\n").unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert_eq!(*theme::current(&run.ctx), Theme::dark());
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Couldn't load theme")),
            "{:?}",
            run.app.error
        );

        let bad_palette = dir.path().join("bad-palette.toml");
        fs::write(&bad_palette, "accent = \"not-a-hex\"\n").unwrap();
        fs::write(&cfg, "[theme]\npath = \"bad-palette.toml\"\n").unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert_eq!(*theme::current(&run.ctx), Theme::dark());
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Couldn't load theme")),
            "{:?}",
            run.app.error
        );

        fs::write(
            &cfg,
            "[theme]\nname = \"rose-pine\"\n[font]\ntext_size = 20\n",
        )
        .unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), BundledTheme::RosePine.theme());
        assert_eq!(run.app.tab().live().unwrap().font_size, 20.0);

        fs::write(&cfg, "[theme\nname = \"light\"\n").unwrap();
        run.app.apply_settings_from(Some(&cfg), |_| None);
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("keeping the previous")),
            "{:?}",
            run.app.error
        );
        assert_eq!(*theme::current(&run.ctx), BundledTheme::RosePine.theme());
        assert_eq!(run.app.tab().live().unwrap().font_size, 20.0);
    }

    #[test]
    fn startup_theme_applies_config_directly_and_surfaces_bad_env_in_banner() {
        use inkmark_view::theme::{self, BundledTheme};

        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        fs::write(&note, "# Hello\n").unwrap();
        let cfg = dir.path().join("config.toml");
        let omarchy = dir.path().join("omarchy/current/theme/colors.toml");
        fs::create_dir_all(omarchy.parent().unwrap()).unwrap();
        fs::write(
            &omarchy,
            "mode = \"light\"\nbackground = \"#fafafa\"\nforeground = \"#101010\"\n",
        )
        .unwrap();
        fs::write(&cfg, "[theme]\nname = \"tokyo-night\"\n").unwrap();

        let mut run = Run::new(dir.path(), Some(note.clone()));
        run.app.apply_settings_with_theme_init(
            Some(&cfg),
            |_| None,
            Some((None, Some(omarchy.clone()))),
        );
        assert!(run.app.error.is_none(), "{:?}", run.app.error);
        assert_eq!(*theme::current(&run.ctx), BundledTheme::TokyoNight.theme());

        // A bad INKMARK_THEME value surfaces in the settings error banner and
        // falls through to config.toml.
        let mut run = Run::new(dir.path(), Some(note));
        let bad_env = os_theme::EnvTheme::parse(std::ffi::OsStr::new("solarized"));
        run.app.apply_settings_with_theme_init(
            Some(&cfg),
            |_| None,
            Some((bad_env, Some(omarchy))),
        );
        assert_eq!(*theme::current(&run.ctx), BundledTheme::TokyoNight.theme());
        assert!(
            run.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("INKMARK_THEME") && e.contains("solarized")),
            "{:?}",
            run.app.error
        );
        assert_eq!(run.app.error, run.app.settings_error);
    }

    #[test]
    fn save_runs_off_ui_thread_and_edits_in_flight_keep_dirty_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r.app.saves.set_writer(move |snap| {
            let receipt = snap.write()?;
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            Ok(receipt)
        });

        // Edit #1 and start async save: returns immediately while worker blocks
        // *after* renaming onto disk (the worst-case disk-poll race window).
        type_into(&mut r.app, "v1\n");
        let tab_id = r.app.tab().id;
        r.app.save();
        assert!(r.app.saves.is_saving(tab_id));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker entered");

        // Disk poll during in-flight save must not falsely flag DiskChanged.
        r.check_disk_now();
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().disk.is_none());

        // Edit #2 while save #1 is still in flight; flush crash recovery.
        type_into(&mut r.app, "v2\n");
        r.app.flush_recovery_now();
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);

        // Release save #1: disk holds v1, doc stays dirty for v2, and recovery
        // swap stays alive to protect v2.
        release_tx.send(()).unwrap();
        r.wait_saves();
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\nv1\n");
        assert!(r.app.tab().doc.is_dirty());
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);

        // Undoing v2 returns to the exact saved v1 state (clean).
        r.app.tab_mut().doc.undo();
        assert_eq!(text(&r.app), "base\nv1\n");
        assert!(!r.app.tab().doc.is_dirty());

        // External write after save #1 is still detected by disk-stamp rules.
        fs::write(&path, "external\n").unwrap();
        r.app.settings.reload = config::ReloadMode::Ask;
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
    }

    #[test]
    fn overlapping_saves_serialize_and_write_latest_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "v0\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r.app.saves.set_writer(move |snap| {
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            snap.write()
        });

        type_into(&mut r.app, "1");
        r.app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        type_into(&mut r.app, "2");
        r.app.save();
        type_into(&mut r.app, "3");
        r.app.save();

        release_tx.send(()).unwrap();
        r.wait_saves();
        assert!(r.app.error.is_none());
        assert!(!r.app.tab().doc.is_dirty());
        assert!(r.app.tab().banner.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), "v0\n123");
    }

    #[test]
    fn switching_tabs_while_saving_commits_to_saved_tab_and_reloads_config() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        let cfg = dir.path().join("config.toml");
        fs::write(&note, "# Note\n").unwrap();
        fs::write(&cfg, "[editor]\nreload = \"auto\"\n").unwrap();

        let mut r = Run::new(dir.path(), Some(note.clone()));
        r.app.font_files = vec![Some(cfg.clone())];
        r.app.apply_settings();
        assert_eq!(r.app.settings.reload, config::ReloadMode::Auto);

        r.app.open_tab(cfg.clone(), true);
        let cfg_idx = r.app.active;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        r.app.saves.set_writer(move |snap| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            snap.write()
        });

        let len = r.app.tab().doc.len();
        let updated = "[editor]\nreload = \"ask\"\n";
        r.app
            .tab_mut()
            .doc
            .apply(
                vec![inkmark_buffer::Edit::replace(0..len, updated)],
                Selection::caret(0),
                Selection::caret(updated.len()),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        r.app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Switch away to note.md before the config save completes.
        r.app.activate(0);
        assert_eq!(r.app.tab().doc.path(), Some(note.as_path()));

        release_tx.send(()).unwrap();
        r.wait_saves();
        assert!(!r.app.tabs[cfg_idx].doc.is_dirty());
        assert_eq!(r.app.settings.reload, config::ReloadMode::Ask);
        assert_eq!(r.app.tab().doc.path(), Some(note.as_path()));
    }

    #[test]
    fn closing_tab_or_window_while_saving_waits_and_surfaces_errors() {
        // A: Closing a tab while its save is in flight (no further edits) waits
        // without prompting, then closes once the save succeeds.
        {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a.md");
            let b = dir.path().join("b.md");
            fs::write(&a, "a\n").unwrap();
            fs::write(&b, "b\n").unwrap();
            let mut r = Run::new(dir.path(), Some(a.clone()));
            r.app.request_open(b.clone());

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            r.app.saves.set_writer(move |snap| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                snap.write()
            });

            type_into(&mut r.app, "B");
            r.app.save();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            r.key(egui::Key::W, egui::Modifiers::COMMAND);
            assert!(r.app.confirm.is_none());
            assert_eq!(r.app.tabs.len(), 2);

            release_tx.send(()).unwrap();
            r.wait_saves();
            assert_eq!(r.app.tabs.len(), 1);
            assert_eq!(fs::read_to_string(&b).unwrap(), "b\nB");
        }

        // B: Closing the window while a save is in flight defers close; if the
        // save errors, the window stays open, dirty stays true, and the error shows.
        {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a.md");
            fs::write(&a, "a\n").unwrap();
            let mut r = Run::new(dir.path(), Some(a.clone()));

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            r.app.saves.set_writer(move |_snap| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "disk read-only",
                ))
            });

            type_into(&mut r.app, "unsaved");
            r.app.save();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            r.close_window();
            assert!(r.app.confirm.is_none());
            assert!(r.sent(&ViewportCommand::CancelClose));
            assert!(!r.sent(&ViewportCommand::Close));

            release_tx.send(()).unwrap();
            r.wait_saves();
            assert!(!r.sent(&ViewportCommand::Close));
            assert!(r.app.after_save.is_empty());
            assert!(r.app.tab().doc.is_dirty());
            assert!(
                r.app
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("disk read-only")),
                "{:?}",
                r.app.error
            );
        }

        // C: Typing *after* a save starts means closing the tab still prompts.
        {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a.md");
            fs::write(&a, "a\n").unwrap();
            let mut r = Run::new(dir.path(), Some(a.clone()));

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let mut first = true;
            r.app.saves.set_writer(move |snap| {
                if first {
                    first = false;
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                snap.write()
            });

            type_into(&mut r.app, "1");
            r.app.save();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            type_into(&mut r.app, "2");

            r.key(egui::Key::W, egui::Modifiers::COMMAND);
            assert_eq!(r.app.confirm, Some(Confirm::CloseTab(r.app.tabs[0].id)));
            release_tx.send(()).unwrap();
            r.wait_saves();
        }
    }

    fn settle_changes(run: &mut Run) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            run.frame(vec![]);
            if run.app.tab().changes.is_settled() {
                break;
            }
            assert!(Instant::now() < deadline, "change marks never settled");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn change_marks_track_open_edit_undo_save_and_save_as() {
        use inkmark_buffer::{LineKind, LineMark};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        fs::write(&file, "line 1\nline 2\nline 3\n").unwrap();

        let mut run = Run::new(dir.path(), Some(file.clone()));
        assert!(run.app.tab().changes.is_settled());
        assert!(run.app.tab().changes.changes().is_empty());

        // Edit: append line 4 and verify mark settles as Added.
        type_into(&mut run.app, "line 4\n");
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(3),
            LineMark {
                kind: Some(LineKind::Added),
                deleted_above: false,
                deleted_below: false,
            }
        );

        // Undo back to baseline clears all marks.
        assert!(run.app.tab_mut().doc.undo().is_some());
        settle_changes(&mut run);
        assert!(run.app.tab().changes.changes().is_empty());

        // Re-apply via redo, then Save resets baseline and clears marks.
        assert!(run.app.tab_mut().doc.redo().is_some());
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(3).kind,
            Some(LineKind::Added)
        );
        run.app.save();
        run.wait_saves();
        assert!(run.app.tab().changes.is_settled());
        assert!(run.app.tab().changes.changes().is_empty());

        // Edit again and Save As resets baseline on the new file.
        type_into(&mut run.app, "line 5\n");
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(4).kind,
            Some(LineKind::Added)
        );
        let copy = dir.path().join("copy.md");
        run.app.save_as(copy);
        run.wait_saves();
        assert!(run.app.tab().changes.is_settled());
        assert!(run.app.tab().changes.changes().is_empty());
    }

    #[test]
    fn change_marks_persist_across_silent_reloads_and_accumulate_agent_edits() {
        use inkmark_buffer::LineKind;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent.md");
        let original = "alpha\nbeta\ngamma\n";
        fs::write(&file, original).unwrap();

        let mut run = Run::new(dir.path(), Some(file.clone()));
        assert!(run.app.tab().changes.changes().is_empty());

        // First external edit (agent modifies line 1).
        fs::write(&file, "alpha\nBETA\ngamma\n").unwrap();
        run.app.poll_tabs_on_disk();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Modified)
        );
        assert!(run.app.tab().changes.changes().mark(2).is_empty());

        // Second external edit (agent adds line 3): both line 1 and line 3 stay marked vs. original load.
        fs::write(&file, "alpha\nBETA\ngamma\ndelta\n").unwrap();
        run.app.poll_tabs_on_disk();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Modified)
        );
        assert_eq!(
            run.app.tab().changes.changes().mark(3).kind,
            Some(LineKind::Added)
        );

        // No-op rewrite / revert back to original baseline clears marks.
        fs::write(&file, original).unwrap();
        run.app.poll_tabs_on_disk();
        settle_changes(&mut run);
        assert!(run.app.tab().changes.changes().is_empty());
    }

    #[test]
    fn change_marks_work_for_read_only_silent_reload_ask_mode_and_dirty_banner() {
        use inkmark_buffer::LineKind;

        let dir = tempfile::tempdir().unwrap();

        // 1. Read-only tab silent reload keeps baseline and marks external changes.
        let log_file = dir.path().join("app.log");
        fs::write(&log_file, "boot\nok\n").unwrap();
        let mut run = Run::new(dir.path(), Some(log_file.clone()));
        assert!(run.app.tab().is_read_only());
        assert!(run.app.tab().changes.changes().is_empty());

        fs::write(&log_file, "boot\nok\nwarn\n").unwrap();
        run.app.poll_tabs_on_disk();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(2).kind,
            Some(LineKind::Added)
        );

        // 2. reload = "ask" + banner Reload keeps baseline and shows diff marks.
        let ask_file = dir.path().join("ask.md");
        fs::write(&ask_file, "one\ntwo\n").unwrap();
        let mut run = Run::new(dir.path(), Some(ask_file.clone()));
        run.app.settings.reload = config::ReloadMode::Ask;
        fs::write(&ask_file, "one\nTWO\n").unwrap();
        run.app.poll_tabs_on_disk();
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));
        run.app.reload();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Modified)
        );

        // 3. Dirty tab: "Keep mine" preserves baseline (user's edits remain marked),
        //    and "Reload" preserves baseline (reloaded disk edits vs. last load are marked).
        let dirty_file = dir.path().join("dirty.md");
        fs::write(&dirty_file, "a\nb\n").unwrap();
        let mut run = Run::new(dir.path(), Some(dirty_file.clone()));
        type_into(&mut run.app, "mine\n");
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(2).kind,
            Some(LineKind::Added)
        );

        fs::write(&dirty_file, "a\nTHEIRS\n").unwrap();
        run.app.poll_tabs_on_disk();
        assert!(matches!(run.app.tab().banner, Some(Banner::DiskChanged)));
        // Keep mine (acknowledge_disk_state): baseline untouched, "mine" still Added.
        run.app.tab_mut().doc.acknowledge_disk_state().unwrap();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(2).kind,
            Some(LineKind::Added)
        );

        // Banner Reload: keeps original load baseline, shows disk change ("THEIRS" Modified).
        run.app.reload();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Modified)
        );
        assert!(run.app.tab().changes.changes().mark(2).is_empty());
    }

    #[test]
    fn change_marks_handle_recovery_rename_and_background_tab_sleep() {
        use inkmark_buffer::LineKind;

        let dir = tempfile::tempdir().unwrap();

        // 1. File swap Restore keeps disk baseline and diffs immediately; Keep disk stays empty.
        let file_a = dir.path().join("rec_restore.md");
        fs::write(&file_a, "first\nsecond\n").unwrap();
        let file_b = dir.path().join("rec_keep.md");
        fs::write(&file_b, "disk only\n").unwrap();

        let rec_dir = dir.path().join("recovery");
        let mut modified_doc = Document::from_text("first\nSECOND\nthird\n");
        modified_doc.set_path(&file_a);
        recovery::write_file_swap(&rec_dir, &file_a, &modified_doc).unwrap();
        let mut other_swap = Document::from_text("discard me\n");
        other_swap.set_path(&file_b);
        recovery::write_file_swap(&rec_dir, &file_b, &other_swap).unwrap();
        let untitled_doc = Document::from_text("draft line 1\ndraft line 2\n");
        recovery::write_untitled_swap(&rec_dir, "draftid01", &untitled_doc).unwrap();

        let mut run = Run::new(dir.path(), [file_a.clone(), file_b.clone()]);
        run.app.recovery_dir = Some(rec_dir);
        run.app.restore_recovery();

        // Find each tab and verify its recovery marks.
        let idx_a = run.app.tab_index(&file_a).unwrap();
        run.app.activate(idx_a);
        assert!(matches!(run.app.tab().banner, Some(Banner::Recovery)));
        run.app.restore_active_recovery();
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Modified)
        );
        assert_eq!(
            run.app.tab().changes.changes().mark(2).kind,
            Some(LineKind::Added)
        );

        let idx_b = run.app.tab_index(&file_b).unwrap();
        run.app.activate(idx_b);
        run.app.keep_disk_active_recovery();
        settle_changes(&mut run);
        assert!(run.app.tab().changes.changes().is_empty());

        // Untitled draft recovered with empty baseline -> all lines Added until saved.
        let idx_u = run
            .app
            .tabs
            .iter()
            .position(|t| t.doc.path().is_none())
            .expect("untitled recovered tab");
        run.app.activate(idx_u);
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(0).kind,
            Some(LineKind::Added)
        );
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Added)
        );
        let saved_draft = dir.path().join("draft_saved.md");
        run.app.save_as(saved_draft);
        run.wait_saves();
        assert!(run.app.tab().changes.changes().is_empty());

        // 2. Sidebar rename/move leaves baseline untouched.
        run.app.activate(idx_a);
        let renamed = dir.path().join("rec_renamed.md");
        fs::rename(&file_a, &renamed).unwrap();
        run.app.tab_mut().doc.moved_to(&renamed, false);
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Modified)
        );

        // 3. Background tab sleeps during silent reload and settles upon switching to it.
        let bg = dir.path().join("bg.md");
        let fg = dir.path().join("fg.md");
        fs::write(&bg, "bg1\n").unwrap();
        fs::write(&fg, "fg1\n").unwrap();
        let mut run = Run::new(dir.path(), [bg.clone(), fg.clone()]);
        let idx_bg = run.app.tab_index(&bg).unwrap();
        let idx_fg = run.app.tab_index(&fg).unwrap();
        run.app.activate(idx_fg);
        run.frame(vec![]);

        fs::write(&bg, "bg1\nbg2\n").unwrap();
        run.app.poll_tabs_on_disk();
        run.frame(vec![]);
        std::thread::sleep(Duration::from_millis(40));
        run.frame(vec![]);
        // Background tab stayed asleep and did not diff yet.
        assert!(!run.app.tabs[idx_bg].changes.is_settled());

        // Switching to the background tab wakes it and settles the diff.
        run.app.activate(idx_bg);
        settle_changes(&mut run);
        assert_eq!(
            run.app.tab().changes.changes().mark(1).kind,
            Some(LineKind::Added)
        );
    }

    #[test]
    fn change_marks_keep_in_flight_edits_against_saved_snapshot_and_preserve_on_error() {
        use inkmark_buffer::LineKind;

        // 1. Save with an in-flight edit resets baseline to the saved snapshot,
        //    so saved lines clear while post-save edits remain marked.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("note.md");
            fs::write(&path, "base\n").unwrap();

            let mut run = Run::new(dir.path(), Some(path.clone()));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let mut first = true;
            run.app.saves.set_writer(move |snap| {
                if first {
                    first = false;
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                snap.write()
            });

            type_into(&mut run.app, "saved\n");
            settle_changes(&mut run);
            assert_eq!(
                run.app.tab().changes.changes().mark(1).kind,
                Some(LineKind::Added)
            );

            run.app.save();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            // Edit while the save is still in flight.
            type_into(&mut run.app, "in-flight\n");
            settle_changes(&mut run);
            assert_eq!(
                run.app.tab().changes.changes().mark(1).kind,
                Some(LineKind::Added)
            );
            assert_eq!(
                run.app.tab().changes.changes().mark(2).kind,
                Some(LineKind::Added)
            );

            // Complete save: baseline must be "base\nsaved\n", not the live buffer.
            release_tx.send(()).unwrap();
            run.wait_saves();
            settle_changes(&mut run);
            assert_eq!(fs::read_to_string(&path).unwrap(), "base\nsaved\n");
            assert!(run.app.tab().doc.is_dirty());
            assert!(run.app.tab().changes.changes().mark(0).is_empty());
            assert!(run.app.tab().changes.changes().mark(1).is_empty());
            assert_eq!(
                run.app.tab().changes.changes().mark(2).kind,
                Some(LineKind::Added)
            );

            // Undoing the in-flight edit matches the saved snapshot and clears marks.
            assert!(run.app.tab_mut().doc.undo().is_some());
            settle_changes(&mut run);
            assert!(!run.app.tab().doc.is_dirty());
            assert!(run.app.tab().changes.changes().is_empty());
        }

        // 2. Save As with an in-flight edit also uses the saved snapshot as baseline.
        {
            let dir = tempfile::tempdir().unwrap();
            let orig = dir.path().join("orig.md");
            let dest = dir.path().join("dest.md");
            fs::write(&orig, "orig\n").unwrap();

            let mut run = Run::new(dir.path(), Some(orig));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            run.app.saves.set_writer(move |snap| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                snap.write()
            });

            type_into(&mut run.app, "copied\n");
            run.app.save_as(dest.clone());
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            type_into(&mut run.app, "after-save-as\n");

            release_tx.send(()).unwrap();
            run.wait_saves();
            settle_changes(&mut run);
            assert_eq!(run.app.tab().doc.path(), Some(dest.as_path()));
            assert_eq!(fs::read_to_string(&dest).unwrap(), "orig\ncopied\n");
            assert!(run.app.tab().doc.is_dirty());
            assert!(run.app.tab().changes.changes().mark(1).is_empty());
            assert_eq!(
                run.app.tab().changes.changes().mark(2).kind,
                Some(LineKind::Added)
            );
        }

        // 3. Failed save does not reset the baseline.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ro.md");
            fs::write(&path, "base\n").unwrap();

            let mut run = Run::new(dir.path(), Some(path));
            run.app.saves.set_writer(|_snap| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "read-only",
                ))
            });

            type_into(&mut run.app, "unsaved\n");
            settle_changes(&mut run);
            assert_eq!(
                run.app.tab().changes.changes().mark(1).kind,
                Some(LineKind::Added)
            );

            run.app.save();
            run.wait_saves();
            settle_changes(&mut run);
            assert!(run.app.tab().doc.is_dirty());
            assert_eq!(
                run.app.tab().changes.changes().mark(1).kind,
                Some(LineKind::Added)
            );
        }
    }

    #[test]
    fn save_as_error_preserves_old_path_and_dirty_state() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("orig.md");
        let dest = dir.path().join("dest.md");
        fs::write(&orig, "orig\n").unwrap();

        let mut r = Run::new(dir.path(), Some(orig.clone()));
        r.app.saves.set_writer(|_snap| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no write access",
            ))
        });

        type_into(&mut r.app, "edited");
        r.app.after_save.defer_window();
        r.app.save_as(dest.clone());
        r.wait_saves();

        assert_eq!(r.app.tab().doc.path(), Some(orig.as_path()));
        assert!(r.app.tab().doc.is_dirty());
        assert!(r.app.after_save.is_empty());
        assert!(
            r.app
                .error
                .as_deref()
                .is_some_and(|e| e.contains("dest.md") && e.contains("no write access")),
            "{:?}",
            r.app.error
        );
    }

    #[test]
    fn reload_flushes_in_flight_save_before_reading_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "old\n").unwrap();

        let mut app = app(dir.path(), Some(path.clone()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        app.saves.set_writer(move |snap| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            snap.write()
        });

        type_into(&mut app, "new\n");
        app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Release the in-flight save shortly after reload() starts waiting.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = release_tx.send(());
        });

        app.reload();
        assert_eq!(text(&app), "old\nnew\n");
        assert!(!app.tab().doc.is_dirty());
    }

    #[test]
    fn multi_target_pending_paths_are_visible_to_conflict_and_tab_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        let u1 = dir.path().join("u1.md");
        let u2 = dir.path().join("u2.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&c, "c\n").unwrap();

        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(c.clone());
        r.app.push_tab(Document::default()); // tab 2: untitled
        r.app.activate(0);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r.app.saves.set_writer(move |snap| {
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            snap.write()
        });

        // Tab 0 (path = a.md): start Save -> a.md (in flight), then queue Save As -> b.md.
        type_into(&mut r.app, "A1");
        r.app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        r.app.save_as(b.clone());

        // Tab 2 (untitled): queue Save As -> u1.md, then queue Save As -> u2.md.
        r.app.activate(2);
        type_into(&mut r.app, "U1");
        r.app.save_as(u1.clone());
        r.app.save_as(u2.clone());

        // tab_index must find non-latest pending targets AND Save As targets for tabs
        // that already have a doc.path().
        assert_eq!(r.app.tab_index(&a), Some(0));
        assert_eq!(r.app.tab_index(&b), Some(0));
        assert_eq!(r.app.tab_index(&u1), Some(2));
        assert_eq!(r.app.tab_index(&u2), Some(2));

        // Export conflict check must catch every pending target, not just the latest.
        assert!(r.app.export_path_conflicts_with_open_tab(&a));
        assert!(r.app.export_path_conflicts_with_open_tab(&b));
        assert!(r.app.export_path_conflicts_with_open_tab(&u1));
        assert!(r.app.export_path_conflicts_with_open_tab(&u2));

        // Another tab (tab 1: c.md) must be blocked from Save As to ANY pending target
        // (including non-latest u1.md and in-flight/queued a.md, b.md).
        r.app.activate(1);
        for target in [&a, &b, &u1, &u2] {
            r.app.error = None;
            r.app.save_as(target.clone());
            assert!(
                r.app
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("already open")),
                "expected conflict for {}: {:?}",
                target.display(),
                r.app.error
            );
        }

        release_tx.send(()).unwrap();
        r.wait_saves();
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nA1");
        assert_eq!(fs::read_to_string(&b).unwrap(), "a\nA1");
        assert_eq!(fs::read_to_string(&u1).unwrap(), "U1");
        assert_eq!(fs::read_to_string(&u2).unwrap(), "U1");
    }

    #[test]
    fn in_flight_save_upgraded_by_same_token_save_as_records_recent_and_wording() {
        // Success path: `save_as` side effect adds to recent even when deduped against in-flight save.
        {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a.md");
            fs::write(&a, "a\n").unwrap();
            let mut r = Run::new(dir.path(), Some(a.clone()));
            r.app.recent = recent::Recent::from_store(None);

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            r.app.saves.set_writer(move |snap| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                snap.write()
            });

            type_into(&mut r.app, "1");
            r.app.save();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // Same token, same path, now via Save As.
            r.app.save_as(a.clone());

            release_tx.send(()).unwrap();
            r.wait_saves();
            assert!(
                r.app.recent.entries().iter().any(|p| same_file(p, &a)),
                "expected {} in recent: {:?}",
                a.display(),
                r.app.recent.entries()
            );
        }

        // Error path: uses Save As wording containing the path.
        {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a.md");
            fs::write(&a, "a\n").unwrap();
            let mut r = Run::new(dir.path(), Some(a.clone()));

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            r.app.saves.set_writer(move |_snap| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "read-only",
                ))
            });

            type_into(&mut r.app, "1");
            r.app.save();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            r.app.save_as(a.clone());

            release_tx.send(()).unwrap();
            r.wait_saves();
            assert!(
                r.app
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("a.md") && e.contains("read-only")),
                "{:?}",
                r.app.error
            );
        }
    }

    #[test]
    fn multiple_deferred_tab_closes_all_close_when_their_saves_complete() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();

        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(b.clone());
        r.app.request_open(c.clone());

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r.app.saves.set_writer(move |snap| {
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            snap.write()
        });

        r.app.activate(0);
        type_into(&mut r.app, "A");
        r.app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        r.app.activate(1);
        type_into(&mut r.app, "B");
        r.app.save();

        // Defer closing BOTH saving tabs before either save finishes.
        r.app.close_tab(0);
        r.app.close_tab(1);
        assert!(r.app.confirm.is_none());
        assert_eq!(r.app.tabs.len(), 3);
        assert_eq!(r.app.after_save.tabs.len(), 2);

        release_tx.send(()).unwrap();
        r.wait_saves();
        assert_eq!(r.app.tabs.len(), 1);
        assert_eq!(r.app.tab().doc.path(), Some(c.as_path()));
        assert!(r.app.after_save.is_empty());
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nA");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\nB");
    }

    #[test]
    fn unrelated_save_error_preserves_other_tab_deferred_close_and_cancels_window_close() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "a\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        fs::write(&c, "c\n").unwrap();

        let mut r = Run::new(dir.path(), Some(a.clone()));
        r.app.request_open(b.clone());
        r.app.request_open(c.clone());

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fail_path = b.clone();
        r.app.saves.set_writer(move |snap| {
            if same_file(snap.path(), &fail_path) {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "b failed",
                ));
            }
            snap.write()
        });

        // Start failing save on tab 1 (b.md), then queue succeeding save on tab 0 (a.md).
        r.app.activate(1);
        type_into(&mut r.app, "B");
        r.app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        r.app.activate(0);
        type_into(&mut r.app, "A");
        r.app.save();

        // Defer closing tab 0 (a.md) AND request window close.
        r.app.close_tab(0);
        r.close_window();
        assert!(r.app.after_save.window);
        assert_eq!(r.app.after_save.tabs, vec![r.app.tabs[0].id]);

        release_tx.send(()).unwrap();
        r.wait_saves();

        // Window close was cancelled because b.md failed, and b.md stays open & dirty.
        assert!(!r.sent(&ViewportCommand::Close));
        assert!(!r.app.after_save.window);
        assert!(r.app.after_save.is_empty());

        // Tab 0 (a.md) still closed once its own save succeeded.
        assert_eq!(r.app.tabs.len(), 2);
        assert!(r.app.tabs.iter().all(|t| t.doc.path() != Some(a.as_path())));
        assert!(
            r.app
                .tabs
                .iter()
                .any(|t| t.doc.path() == Some(b.as_path()) && t.doc.is_dirty())
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nA");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b\n");
    }

    #[test]
    fn external_write_during_in_flight_save_blocks_follow_up_save_with_banner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "v0\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        let (renamed_tx, renamed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r.app.saves.set_writer(move |snap| {
            let receipt = snap.write()?;
            if first {
                first = false;
                let _ = renamed_tx.send(());
                let _ = release_rx.recv();
            }
            Ok(receipt)
        });

        // Save #1 lands on disk, then pauses before returning its receipt to UI.
        type_into(&mut r.app, "v1\n");
        r.app.save();
        renamed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "v0\nv1\n");

        // An external writer modifies the file before save #1's receipt is applied.
        fs::write(&path, "external\n").unwrap();

        // User edits further and enqueues save #2 while save #1 is still in flight.
        type_into(&mut r.app, "v2\n");
        r.app.after_save.defer_tab(r.app.tab().id);
        r.app.save();

        // Release save #1 and wait for queue drain: save #2 must NOT overwrite
        // the external bytes and must surface Banner::DiskChanged instead.
        release_tx.send(()).unwrap();
        r.wait_saves();

        assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        assert!(matches!(r.app.tab().disk, Some(Banner::DiskChanged)));
        assert_eq!(text(&r.app), "v0\nv1\nv2\n");
        assert!(r.app.tab().doc.is_dirty());
        assert!(r.app.after_save.is_empty());
        assert_eq!(r.app.tabs.len(), 1);
    }

    #[test]
    fn restore_active_recovery_flushes_in_flight_save_before_restoring() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut app = app(dir.path(), Some(path.clone()));
        app.recovery_dir = Some(rec_dir.clone());
        let swap_path = recovery::write_file_swap_bytes(&rec_dir, &path, b"recovered text\n")
            .unwrap()
            .unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        app.saves.set_writer(move |snap| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            snap.write()
        });

        // Start an in-flight save while a recovery entry is attached to the tab.
        type_into(&mut app, "typed\n");
        app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Type one more edit so the in-flight save does not clear dirty/recovery on commit.
        type_into(&mut app, "more\n");
        app.tab_mut().recovery = Some(PendingRecovery::File {
            swap_path: swap_path.clone(),
            missing_on_disk: false,
        });
        app.tab_mut().recovery_path = Some(swap_path);
        app.tab_mut().banner = Some(Banner::Recovery);

        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = release_tx.send(());
        });

        app.restore_active_recovery();
        // In-flight save was flushed before recovery restored, so no pending save remains
        // to race with or overwrite the post-restore document state.
        assert!(!app.saves.has_pending());
        assert_eq!(text(&app), "recovered text\n");
        assert!(app.tab().doc.is_dirty());
        assert!(app.tab().recovery.is_none());
    }

    #[test]
    fn autosave_is_disabled_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        assert!(!r.app.settings.autosave);

        type_into(&mut r.app, "edited\n");
        let ctx = r.app.ctx.clone();
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));

        assert!(!r.app.saves.has_pending());
        assert!(r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");
    }

    #[test]
    fn autosave_writes_after_debounce_resets_on_typing_and_clears_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recovery");
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.recovery_dir = Some(rec_dir.clone());
        let ctx = r.app.ctx.clone();

        // Edit #1 and write a crash-recovery swap so we verify autosave cleans it up.
        type_into(&mut r.app, "one");
        r.app.flush_recovery_now();
        assert_eq!(recovery::scan_recovery_dir(&rec_dir).entries.len(), 1);

        r.app.settings.autosave = true;
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        assert!(!r.app.saves.has_pending());

        // Before the first deadline: still dirty, nothing written.
        let t1 = t0 + Duration::from_millis(1000);
        r.app.sync_dirty_buffers_at(&ctx, t1);
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");

        // Continued typing resets the debounce timer.
        type_into(&mut r.app, " two");
        r.app.sync_dirty_buffers_at(&ctx, t1);

        // Past the original deadline (t0 + 1500 ms), still before t1 + 1500 ms.
        r.app.sync_dirty_buffers_at(
            &ctx,
            t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_millis(100),
        );
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");

        // At the reset deadline: autosave fires through SaveQueue.
        r.app
            .sync_dirty_buffers_at(&ctx, t1 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.wait_saves();

        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\none two");
        assert!(recovery::scan_recovery_dir(&rec_dir).entries.is_empty());
    }

    #[test]
    fn autosave_pauses_on_disk_changed_and_disk_missing_for_active_and_background_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.md");
        let path_b = dir.path().join("b.md");
        fs::write(&path_a, "a0\n").unwrap();
        fs::write(&path_b, "b0\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path_a.clone()));
        r.app.open_tab(path_b.clone(), true);
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        // Edit background tab (a.md) and active tab (b.md).
        r.app.jump_tab(0);
        type_into(&mut r.app, "a-edit\n");
        r.app.jump_tab(1);
        type_into(&mut r.app, "b-edit\n");

        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);

        // External change on background tab (a.md) and deletion on active tab (b.md).
        fs::write(&path_a, "a-external\n").unwrap();
        fs::remove_file(&path_b).unwrap();
        r.check_disk_now();

        assert!(matches!(r.app.tabs[0].disk, Some(Banner::DiskChanged)));
        assert!(r.app.tabs[0].banner.is_none());
        assert!(matches!(r.app.tabs[1].disk, Some(Banner::DiskMissing)));
        assert!(matches!(r.app.tabs[1].banner, Some(Banner::DiskMissing)));

        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&path_a).unwrap(), "a-external\n");
        assert!(!path_b.exists());

        // Reverse: background tab missing (no banner) and active tab externally modified.
        let dir2 = tempfile::tempdir().unwrap();
        let path_c = dir2.path().join("c.md");
        let path_d = dir2.path().join("d.md");
        fs::write(&path_c, "c0\n").unwrap();
        fs::write(&path_d, "d0\n").unwrap();
        let mut r2 = Run::new(dir2.path(), Some(path_c.clone()));
        r2.app.open_tab(path_d.clone(), true);
        r2.app.settings.autosave = true;
        let ctx2 = r2.app.ctx.clone();

        r2.app.jump_tab(0);
        type_into(&mut r2.app, "c-edit\n");
        r2.app.jump_tab(1);
        type_into(&mut r2.app, "d-edit\n");

        let t1 = Instant::now();
        r2.app.sync_dirty_buffers_at(&ctx2, t1);

        fs::remove_file(&path_c).unwrap();
        fs::write(&path_d, "d-external\n").unwrap();
        r2.check_disk_now();

        assert!(matches!(r2.app.tabs[0].disk, Some(Banner::DiskMissing)));
        assert!(r2.app.tabs[0].banner.is_none());
        assert!(matches!(r2.app.tabs[1].disk, Some(Banner::DiskChanged)));
        assert!(matches!(r2.app.tabs[1].banner, Some(Banner::DiskChanged)));

        r2.app
            .sync_dirty_buffers_at(&ctx2, t1 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r2.app.saves.has_pending());
        assert!(!path_c.exists());
        assert_eq!(fs::read_to_string(&path_d).unwrap(), "d-external\n");

        // Disk changes or disappears AFTER scheduling and BEFORE poll_tabs_on_disk runs.
        let dir3 = tempfile::tempdir().unwrap();
        let path_e = dir3.path().join("e.md");
        let path_f = dir3.path().join("f.md");
        fs::write(&path_e, "e0\n").unwrap();
        fs::write(&path_f, "f0\n").unwrap();
        let mut r3 = Run::new(dir3.path(), Some(path_e.clone()));
        r3.app.open_tab(path_f.clone(), true);
        r3.app.settings.autosave = true;
        let ctx3 = r3.app.ctx.clone();

        r3.app.jump_tab(0);
        type_into(&mut r3.app, "e-edit\n");
        r3.app.jump_tab(1);
        type_into(&mut r3.app, "f-edit\n");

        let t2 = Instant::now();
        r3.app.sync_dirty_buffers_at(&ctx3, t2);
        assert!(r3.app.tabs[0].disk.is_none());
        assert!(r3.app.tabs[1].disk.is_none());

        // Mutate disk without running poll_tabs_on_disk.
        fs::write(&path_e, "e-external\n").unwrap();
        fs::remove_file(&path_f).unwrap();

        r3.app
            .sync_dirty_buffers_at(&ctx3, t2 + save::AUTOSAVE_DEBOUNCE);
        assert!(!r3.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&path_e).unwrap(), "e-external\n");
        assert!(!path_f.exists());
        assert!(matches!(r3.app.tabs[0].disk, Some(Banner::DiskChanged)));
        assert!(r3.app.tabs[0].banner.is_none());
        assert!(matches!(r3.app.tabs[1].disk, Some(Banner::DiskMissing)));
        assert!(matches!(r3.app.tabs[1].banner, Some(Banner::DiskMissing)));

        // Worker-side guard: file deleted after enqueue while worker is busy on another tab.
        let dir4 = tempfile::tempdir().unwrap();
        let blocker_path = dir4.path().join("blocker.md");
        let target_path = dir4.path().join("target.md");
        fs::write(&blocker_path, "blk0\n").unwrap();
        fs::write(&target_path, "tgt0\n").unwrap();
        let mut r4 = Run::new(dir4.path(), Some(blocker_path.clone()));
        r4.app.open_tab(target_path.clone(), true);
        r4.app.settings.autosave = true;
        let ctx4 = r4.app.ctx.clone();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r4.app.saves.set_writer(move |snap| {
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            snap.write()
        });

        r4.app.jump_tab(0);
        type_into(&mut r4.app, "blk1\n");
        r4.app.save();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        r4.app.jump_tab(1);
        type_into(&mut r4.app, "tgt1\n");
        let t3 = Instant::now();
        r4.app.sync_dirty_buffers_at(&ctx4, t3);
        r4.app
            .sync_dirty_buffers_at(&ctx4, t3 + save::AUTOSAVE_DEBOUNCE);
        // Autosave for target.md is now queued behind blocker.md with ExpectedPresent.
        fs::remove_file(&target_path).unwrap();

        release_tx.send(()).unwrap();
        r4.app.flush_saves();
        assert!(!target_path.exists());
        assert!(matches!(r4.app.tabs[1].disk, Some(Banner::DiskMissing)));
        assert!(matches!(r4.app.tabs[1].banner, Some(Banner::DiskMissing)));
        assert!(r4.app.tabs[1].doc.is_dirty());
    }

    #[test]
    fn autosave_skips_untitled_read_only_pending_recovery_and_open_confirm() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Run::new(dir.path(), None);
        r.app.settings.autosave = true;
        let (dialog_tx, dialog_rx) = mpsc::channel();
        r.app.dialog_hook = Some(dialog_tx);
        let ctx = r.app.ctx.clone();

        // 1. Untitled tab: never autosaves and never opens Save As.
        type_into(&mut r.app, "untitled draft\n");
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert!(dialog_rx.try_recv().is_err());
        assert!(r.app.tab().doc.is_dirty());

        // 2. Read-only tab: skipped even if marked dirty.
        let ro_path = dir.path().join("notes.txt");
        fs::write(&ro_path, "readonly\n").unwrap();
        r.app.open_tab(ro_path.clone(), true);
        let ro_idx = r.app.active;
        assert!(r.app.tabs[ro_idx].is_read_only());
        r.app.tabs[ro_idx]
            .doc
            .apply(
                vec![inkmark_buffer::Edit::insert(0, "x")],
                Selection::caret(0),
                Selection::caret(1),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        let t1 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t1);
        r.app
            .sync_dirty_buffers_at(&ctx, t1 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&ro_path).unwrap(), "readonly\n");

        // 3. Pending recovery prompt: skipped until resolved.
        let rec_dir = dir.path().join("recovery");
        let rec_path = dir.path().join("recovered.md");
        fs::write(&rec_path, "disk\n").unwrap();
        let swap_path = recovery::write_file_swap_bytes(&rec_dir, &rec_path, b"swap\n")
            .unwrap()
            .unwrap();
        r.app.open_tab(rec_path.clone(), true);
        let rec_idx = r.app.active;
        r.app.tabs[rec_idx]
            .doc
            .apply(
                vec![inkmark_buffer::Edit::insert(0, "dirty ")],
                Selection::caret(0),
                Selection::caret(6),
                inkmark_buffer::EditKind::Other,
            )
            .unwrap();
        let rec_epoch = r.app.tabs[rec_idx].doc.epoch();
        r.app.tabs[rec_idx].dirty_seen_epoch = rec_epoch;
        r.app.tabs[rec_idx].recovery = Some(PendingRecovery::File {
            swap_path: swap_path.clone(),
            missing_on_disk: false,
        });
        r.app.tabs[rec_idx].recovery_path = Some(swap_path);
        r.app.tabs[rec_idx].banner = Some(Banner::Recovery);

        let t2 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t2);
        r.app
            .sync_dirty_buffers_at(&ctx, t2 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&rec_path).unwrap(), "disk\n");

        // 4. Open close confirmation dialog: pauses autosave while confirm is open.
        let confirm_path = dir.path().join("confirm.md");
        fs::write(&confirm_path, "orig\n").unwrap();
        r.app.open_tab(confirm_path.clone(), true);
        let confirm_idx = r.app.active;
        type_into(&mut r.app, "edited\n");
        r.app.close_tab(confirm_idx);
        assert!(r.app.confirm.is_some());

        let t3 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t3);
        r.app
            .sync_dirty_buffers_at(&ctx, t3 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&confirm_path).unwrap(), "orig\n");

        // Cancelling the close confirmation allows autosave to schedule and save.
        r.app.confirm = None;
        let t4 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t4);
        r.app
            .sync_dirty_buffers_at(&ctx, t4 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.app.flush_saves();
        assert!(!r.app.tabs[confirm_idx].doc.is_dirty());
        assert_eq!(fs::read_to_string(&confirm_path).unwrap(), "orig\nedited\n");
        assert!(dialog_rx.try_recv().is_err());
    }

    #[test]
    fn autosave_waits_for_in_flight_autosave_and_manual_save_without_duplicate_enqueues() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mut first = true;
        {
            let writes = Arc::clone(&writes);
            r.app.saves.set_writer(move |snap| {
                if first {
                    first = false;
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                let receipt = snap.write()?;
                writes
                    .lock()
                    .unwrap()
                    .push(fs::read_to_string(receipt.path()).unwrap());
                Ok(receipt)
            });
        }

        // Edit #1 and let autosave #1 start and block inside the worker.
        type_into(&mut r.app, "v1\n");
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        let t1 = t0 + save::AUTOSAVE_DEBOUNCE;
        r.app.sync_dirty_buffers_at(&ctx, t1);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Edit #2 while autosave #1 is still in flight.
        type_into(&mut r.app, "v2\n");
        let t2 = t1 + Duration::from_millis(100);
        r.app.sync_dirty_buffers_at(&ctx, t2);

        // Advance well past edit #2's deadline while save #1 is still blocked:
        // must NOT enqueue a duplicate save behind save #1.
        let t3 = t2 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1);
        r.app.sync_dirty_buffers_at(&ctx, t3);

        // Release save #1 and drain: only save #1 ran, and the tab stays dirty for v2.
        release_tx.send(()).unwrap();
        r.app.flush_saves();
        assert_eq!(*writes.lock().unwrap(), vec!["base\nv1\n"]);
        assert!(r.app.tab().doc.is_dirty());

        // Next sync after save #1 completes sees elapsed debounce and enqueues save #2.
        r.app.sync_dirty_buffers_at(&ctx, t3);
        assert!(r.app.saves.has_pending());
        r.app.flush_saves();
        assert_eq!(
            *writes.lock().unwrap(),
            vec!["base\nv1\n", "base\nv1\nv2\n"]
        );
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\nv1\nv2\n");

        // No duplicate enqueue while a manual save is in flight.
        let dir2 = tempfile::tempdir().unwrap();
        let manual_path = dir2.path().join("manual.md");
        fs::write(&manual_path, "m0\n").unwrap();
        let mut r2 = Run::new(dir2.path(), Some(manual_path.clone()));
        r2.app.settings.autosave = true;
        let ctx2 = r2.app.ctx.clone();

        let (m_entered_tx, m_entered_rx) = mpsc::channel();
        let (m_release_tx, m_release_rx) = mpsc::channel();
        let m_writes = Arc::new(std::sync::Mutex::new(0usize));
        {
            let m_writes = Arc::clone(&m_writes);
            r2.app.saves.set_writer(move |snap| {
                let _ = m_entered_tx.send(());
                let _ = m_release_rx.recv();
                *m_writes.lock().unwrap() += 1;
                snap.write()
            });
        }

        type_into(&mut r2.app, "m1\n");
        let tm0 = Instant::now();
        r2.app.sync_dirty_buffers_at(&ctx2, tm0);
        r2.app.save();
        m_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Debounce expires while manual save is still running: must not enqueue a second write.
        r2.app.sync_dirty_buffers_at(
            &ctx2,
            tm0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1),
        );
        m_release_tx.send(()).unwrap();
        r2.app.flush_saves();
        assert_eq!(*m_writes.lock().unwrap(), 1);
        assert!(!r2.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&manual_path).unwrap(), "m0\nm1\n");
    }

    #[test]
    fn autosave_respects_live_config_hot_reload() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let path = dir.path().join("note.md");
        fs::write(&cfg, "[editor]\nautosave = true\n").unwrap();
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.font_files = vec![Some(cfg.clone())];
        r.app.apply_settings();
        assert!(r.app.settings.autosave);
        let ctx = r.app.ctx.clone();

        // Edit and arm autosave timer.
        type_into(&mut r.app, "edited\n");
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        assert!(matches!(
            r.app.tab().autosave,
            AutosaveState::Pending { .. }
        ));

        // Toggle autosave = false mid-timer: cancels pending autosave.
        fs::write(&cfg, "[editor]\nautosave = false\n").unwrap();
        r.app.apply_settings();
        assert!(!r.app.settings.autosave);
        assert_eq!(r.app.tab().autosave, AutosaveState::Idle);

        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert!(r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");

        // Toggle autosave = true: schedules the already-dirty tab.
        fs::write(&cfg, "[editor]\nautosave = true\n").unwrap();
        r.app.apply_settings();
        assert!(r.app.settings.autosave);

        let t1 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t1);
        assert!(matches!(
            r.app.tab().autosave,
            AutosaveState::Pending { .. }
        ));

        r.app
            .sync_dirty_buffers_at(&ctx, t1 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.wait_saves();
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\nedited\n");
    }

    #[test]
    fn autosave_is_cancelled_when_tab_reloads_or_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path_reload = dir.path().join("reload.md");
        let path_close = dir.path().join("close.md");
        fs::write(&path_reload, "disk-reload\n").unwrap();
        fs::write(&path_close, "disk-close\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path_reload.clone()));
        r.app.open_tab(path_close.clone(), true);
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        // Schedule autosave on both tabs.
        r.app.jump_tab(0);
        type_into(&mut r.app, "stale ");
        r.app.jump_tab(1);
        type_into(&mut r.app, "discarded ");
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);

        // Reload tab 0 and remove (discard) tab 1 before the deadline.
        r.app.jump_tab(0);
        r.app.reload();
        r.app.remove_tab(1);

        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert_eq!(fs::read_to_string(&path_reload).unwrap(), "disk-reload\n");
        assert_eq!(fs::read_to_string(&path_close).unwrap(), "disk-close\n");
    }

    #[test]
    fn autosave_retries_newer_edits_after_in_flight_save_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let attempts = Arc::new(std::sync::Mutex::new(0usize));
        {
            let attempts = Arc::clone(&attempts);
            r.app.saves.set_writer(move |snap| {
                let n = {
                    let mut guard = attempts.lock().unwrap();
                    *guard += 1;
                    *guard
                };
                if n == 1 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    return Err(std::io::Error::other("transient write error"));
                }
                snap.write()
            });
        }

        // Edit #1 starts autosave #1, which blocks in the worker and will fail.
        type_into(&mut r.app, "v1\n");
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        let t1 = t0 + save::AUTOSAVE_DEBOUNCE;
        r.app.sync_dirty_buffers_at(&ctx, t1);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Edit #2 arrives while save #1 is still in flight.
        type_into(&mut r.app, "v2\n");
        let edit2_epoch = r.app.tab().doc.epoch();
        let t2 = t1 + Duration::from_millis(100);
        r.app.sync_dirty_buffers_at(&ctx, t2);
        assert!(matches!(
            r.app.tab().autosave,
            AutosaveState::Pending { epoch, .. } if epoch == edit2_epoch
        ));

        // Save #1 fails: error is surfaced, but edit #2's Pending state is not
        // overwritten with Attempted { epoch: edit2_epoch }.
        release_tx.send(()).unwrap();
        r.app.flush_saves();
        assert!(r.app.error.is_some());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");
        assert!(matches!(
            r.app.tab().autosave,
            AutosaveState::Pending { epoch, .. } if epoch == edit2_epoch
        ));

        // Once edit #2's debounce elapses, autosave writes the newer edits.
        r.app
            .sync_dirty_buffers_at(&ctx, t2 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.app.flush_saves();
        assert_eq!(*attempts.lock().unwrap(), 2);
        assert!(r.app.error.is_none());
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\nv1\nv2\n");

        // When a same-path failure has no newer edits, Attempted suppresses
        // spinning retries until the user edits again.
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("fail.md");
        fs::write(&path2, "orig\n").unwrap();
        let mut r2 = Run::new(dir2.path(), Some(path2.clone()));
        r2.app.settings.autosave = true;
        let ctx2 = r2.app.ctx.clone();
        let attempts2 = Arc::new(std::sync::Mutex::new(0usize));
        {
            let attempts2 = Arc::clone(&attempts2);
            r2.app.saves.set_writer(move |_snap| {
                *attempts2.lock().unwrap() += 1;
                Err(std::io::Error::other("disk full"))
            });
        }
        type_into(&mut r2.app, "x");
        let epoch_fail = r2.app.tab().doc.epoch();
        let tf0 = Instant::now();
        r2.app.sync_dirty_buffers_at(&ctx2, tf0);
        r2.app
            .sync_dirty_buffers_at(&ctx2, tf0 + save::AUTOSAVE_DEBOUNCE);
        r2.app.flush_saves();
        assert_eq!(*attempts2.lock().unwrap(), 1);
        assert_eq!(
            r2.app.tab().autosave,
            AutosaveState::Attempted { epoch: epoch_fail }
        );
        r2.app.sync_dirty_buffers_at(
            &ctx2,
            tf0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(10),
        );
        assert!(!r2.app.saves.has_pending());
        assert_eq!(*attempts2.lock().unwrap(), 1);
    }

    #[test]
    fn autosave_is_not_blocked_by_failed_save_as() {
        let dir = tempfile::tempdir().unwrap();
        let real_path = dir.path().join("real.md");
        let other_path = dir.path().join("other.md");
        fs::write(&real_path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(real_path.clone()));
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        let fail_target = other_path.clone();
        r.app.saves.set_writer(move |snap| {
            if same_file(snap.path(), &fail_target) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "read-only destination",
                ));
            }
            snap.write()
        });

        type_into(&mut r.app, "edited\n");
        let edit_epoch = r.app.tab().doc.epoch();
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        assert!(matches!(
            r.app.tab().autosave,
            AutosaveState::Pending { epoch, .. } if epoch == edit_epoch
        ));

        // Save As to an unwritable path fails, but must not stamp Attempted on
        // the tab's real file.
        r.app.save_as(other_path.clone());
        r.app.flush_saves();
        assert!(r.app.error.is_some());
        assert!(!other_path.exists());
        assert!(matches!(
            r.app.tab().autosave,
            AutosaveState::Pending { epoch, .. } if epoch == edit_epoch
        ));

        // Debounce elapses: autosave still writes the tab's real file.
        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.app.flush_saves();
        assert!(r.app.error.is_none());
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&real_path).unwrap(), "base\nedited\n");
    }

    #[test]
    fn autosave_surfaces_disk_status_error_without_spinning() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let path = sub.join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        type_into(&mut r.app, "edited\n");
        let epoch1 = r.app.tab().doc.epoch();
        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);

        // Replace parent directory with a regular file so disk_status() returns
        // an IO error (ENOTDIR) rather than NotFound.
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&sub).unwrap();
        fs::write(&sub, "not a directory").unwrap();

        let t1 = t0 + save::AUTOSAVE_DEBOUNCE;
        r.app.sync_dirty_buffers_at(&ctx, t1);
        assert!(!r.app.saves.has_pending());
        assert_eq!(
            r.app.tab().autosave,
            AutosaveState::Attempted { epoch: epoch1 }
        );
        let err = r.app.error.as_deref().expect("error banner should be set");
        assert!(err.contains("Couldn't save"), "unexpected error: {err}");

        // Clearing the banner and advancing without further edits must not spin.
        r.app.error = None;
        r.app
            .sync_dirty_buffers_at(&ctx, t1 + Duration::from_secs(10));
        assert!(r.app.error.is_none());
        assert!(!r.app.saves.has_pending());

        // A new edit bumps the epoch and surfaces the error once for that epoch.
        type_into(&mut r.app, "more\n");
        let epoch2 = r.app.tab().doc.epoch();
        let t2 = t1 + Duration::from_secs(11);
        r.app.sync_dirty_buffers_at(&ctx, t2);
        r.app
            .sync_dirty_buffers_at(&ctx, t2 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.error.is_some());
        assert_eq!(
            r.app.tab().autosave,
            AutosaveState::Attempted { epoch: epoch2 }
        );
    }

    #[test]
    fn autosave_stays_paused_after_dismissing_disk_missing_but_creates_new_cli_path() {
        // 1. Deleted file + Dismiss banner: autosave stays paused across edits
        // until manual save or a new disk stamp.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "orig\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.settings.autosave = true;
        let ctx = r.app.ctx.clone();

        type_into(&mut r.app, "edit1");
        fs::remove_file(&path).unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskMissing)));

        r.click_text("Dismiss");
        assert!(r.app.tab().banner.is_none());
        assert!(r.app.tab().disk.is_none());
        assert!(!r.app.tab().doc.has_disk_stamp());
        assert!(r.app.tab().acknowledged_missing);

        let t0 = Instant::now();
        r.app.sync_dirty_buffers_at(&ctx, t0);
        r.app
            .sync_dirty_buffers_at(&ctx, t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert!(!path.exists());

        // Further edits still do not recreate the deleted file via autosave.
        type_into(&mut r.app, " edit2");
        let t1 = t0 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(2);
        r.app.sync_dirty_buffers_at(&ctx, t1);
        r.app
            .sync_dirty_buffers_at(&ctx, t1 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1));
        assert!(!r.app.saves.has_pending());
        assert!(!path.exists());

        // Manual save recreates the file and resumes autosave for later edits.
        r.app.save();
        r.wait_saves();
        assert!(path.exists());
        assert!(!r.app.tab().acknowledged_missing);
        assert!(r.app.tab().doc.has_disk_stamp());
        assert_eq!(fs::read_to_string(&path).unwrap(), "orig\nedit1 edit2");

        type_into(&mut r.app, " edit3");
        let t2 = t1 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(2);
        r.app.sync_dirty_buffers_at(&ctx, t2);
        r.app
            .sync_dirty_buffers_at(&ctx, t2 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.wait_saves();
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "orig\nedit1 edit2 edit3"
        );

        // 2. Dismissed DiskMissing followed by external recreation + "Keep mine"
        // establishes a fresh disk stamp and resumes autosave.
        fs::remove_file(&path).unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskMissing)));
        r.click_text("Dismiss");
        type_into(&mut r.app, " mine");
        assert!(r.app.tab().acknowledged_missing);

        fs::write(&path, "recreated externally\n").unwrap();
        r.check_disk_now();
        assert!(matches!(r.app.tab().banner, Some(Banner::DiskChanged)));
        r.click_text("Keep mine");
        assert!(r.app.tab().doc.has_disk_stamp());
        assert!(!r.app.tab().acknowledged_missing);

        let t3 = t2 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(2);
        r.app.sync_dirty_buffers_at(&ctx, t3);
        r.app
            .sync_dirty_buffers_at(&ctx, t3 + save::AUTOSAVE_DEBOUNCE);
        assert!(r.app.saves.has_pending());
        r.wait_saves();
        assert!(!r.app.tab().doc.is_dirty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "orig\nedit1 edit2 edit3 mine"
        );

        // 3. Brand-new non-existent CLI path still creates the file via autosave.
        let new_path = dir.path().join("brand-new.md");
        assert!(!new_path.exists());
        let mut r_new = Run::new(dir.path(), Some(new_path.clone()));
        r_new.app.settings.autosave = true;
        let ctx_new = r_new.app.ctx.clone();
        assert!(!r_new.app.tab().doc.has_disk_stamp());
        assert!(!r_new.app.tab().acknowledged_missing);

        type_into(&mut r_new.app, "hello new file\n");
        let tn0 = Instant::now();
        r_new.app.sync_dirty_buffers_at(&ctx_new, tn0);
        r_new
            .app
            .sync_dirty_buffers_at(&ctx_new, tn0 + save::AUTOSAVE_DEBOUNCE);
        assert!(r_new.app.saves.has_pending());
        r_new.wait_saves();
        assert!(!r_new.app.tab().doc.is_dirty());
        assert_eq!(fs::read_to_string(&new_path).unwrap(), "hello new file\n");
    }

    #[test]
    fn autosave_overdue_pending_schedules_short_retry_while_save_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();

        let mut r = Run::new(dir.path(), Some(path.clone()));
        r.app.settings.autosave = true;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut first = true;
        r.app.saves.set_writer(move |snap| {
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            snap.write()
        });

        type_into(&mut r.app, "v1\n");
        let t0 = Instant::now();
        r.app.sync_autosave_at(t0);
        let t1 = t0 + save::AUTOSAVE_DEBOUNCE;
        r.app.sync_autosave_at(t1);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        type_into(&mut r.app, "v2\n");
        let t2 = t1 + Duration::from_millis(50);
        let _ = r.app.sync_autosave_at(t2);

        // Overdue while save #1 is still in flight: registers a short retry due
        // timestamp rather than returning None.
        let t3 = t2 + save::AUTOSAVE_DEBOUNCE + Duration::from_secs(1);
        assert_eq!(
            r.app.sync_autosave_at(t3),
            Some(t3 + save::AUTOSAVE_BUSY_RETRY)
        );

        release_tx.send(()).unwrap();
        r.app.flush_saves();
        assert_eq!(r.app.sync_autosave_at(t3), None);
        r.app.flush_saves();
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\nv1\nv2\n");
    }

    fn settle_palette_files(run: &mut Run) {
        for _ in 0..1000 {
            run.frame(vec![]);
            if run.app.palette.files_settled() {
                run.frame(vec![]);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("palette folder scan did not settle");
    }

    fn focus_palette_field(run: &mut Run) {
        let field = egui::Id::unique("palette_query");
        for _ in 0..6 {
            if run.ctx.memory(|m| m.has_focus(field)) {
                return;
            }
            run.frame(vec![]);
        }
        assert!(
            run.ctx.memory(|m| m.has_focus(field)),
            "palette query field did not gain focus"
        );
    }

    #[test]
    fn command_palette_runs_unbound_and_editor_actions_and_restores_focus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "hello world\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path.clone()));
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // Ctrl+P triggers native Print (M8) and must not open the palette.
        run.app.print_hook = Some(Arc::new(|_| print::PrintOutcome::Cancelled));
        run.key(egui::Key::P, egui::Modifiers::COMMAND);
        assert!(!run.app.palette.is_open());

        // Rebind ExportPdf so we can verify the palette reflects live KeyMap chords.
        run.app.keys.set(
            Action::ExportPdf,
            vec![inkmark_view::keys::Chord::parse("Ctrl+Alt+E").unwrap()],
        );

        let (dialog_tx, dialog_rx) = mpsc::channel();
        run.app.dialog_hook = Some(dialog_tx);

        // Ctrl+Shift+P opens command palette in '>' mode.
        let ctrl_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::P, ctrl_shift);
        assert!(run.app.palette.is_open());
        assert_eq!(run.app.palette.mode(), PaletteMode::Commands);
        assert_eq!(run.app.palette.query(), ">");
        focus_palette_field(&mut run);
        assert!(!run.app.tab().code.has_focus(&run.ctx));

        // Typing filters commands without editing the underlying document.
        run.frame(vec![egui::Event::Text("export".into())]);
        assert_eq!(text(&run.app), "hello world\n");
        assert_eq!(run.app.palette.selected(), 0);
        run.key(egui::Key::ArrowDown, egui::Modifiers::NONE);
        assert_eq!(run.app.palette.selected(), 1);
        run.key(egui::Key::ArrowUp, egui::Modifiers::NONE);
        assert_eq!(run.app.palette.selected(), 0);

        run.frame(vec![egui::Event::Text(" pdf".into())]);
        assert_eq!(text(&run.app), "hello world\n");
        assert!(run.text_rect("File  Export as PDF").is_some());
        assert!(run.text_rect("Ctrl+Alt+E").is_some());

        // Enter runs the unbound/rebound ExportPdf action and closes the palette.
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert!(matches!(
            dialog_rx.try_recv(),
            Ok(DialogKind::ExportPdf { .. })
        ));
        // Clear pending dialog so subsequent interactions proceed.
        run.app.dialog = None;
        run.frame(vec![]);

        // Select "hello" and run an editor action (Bold) via the command palette.
        run.app
            .tab_mut()
            .code
            .set_selection(Selection { anchor: 0, head: 5 });
        run.frame(vec![]);
        run.key(egui::Key::P, ctrl_shift);
        focus_palette_field(&mut run);
        run.frame(vec![egui::Event::Text("toggle bold".into())]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert_eq!(text(&run.app), "**hello** world\n");
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // Arrow lock works immediately after closing the palette.
        let before = run.app.tab().code.selection();
        run.key(egui::Key::ArrowRight, egui::Modifiers::NONE);
        assert!(run.app.tab().code.has_focus(&run.ctx));
        assert_ne!(run.app.tab().code.selection(), before);

        // Escape closes the palette and restores focus to Live pane too.
        run.app.focus_pane(&run.ctx, Pane::Live);
        run.frame(vec![]);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
        run.key(egui::Key::P, ctrl_shift);
        focus_palette_field(&mut run);
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));

        // Pressing Ctrl+Shift+P while already open in Commands mode toggles closed.
        run.key(egui::Key::P, ctrl_shift);
        assert!(run.app.palette.is_open());
        run.key(egui::Key::P, ctrl_shift);
        assert!(!run.app.palette.is_open());
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));

        // Clicking a command row runs the action and restores focus on the next frame.
        let outline_before = run.app.layout.outline_visible;
        run.key(egui::Key::P, ctrl_shift);
        focus_palette_field(&mut run);
        run.frame(vec![egui::Event::Text("outline".into())]);
        run.click_text("View  Show or hide the outline");
        assert!(!run.app.palette.is_open());
        assert_ne!(run.app.layout.outline_visible, outline_before);
        run.frame(vec![]);
        assert!(run.app.tab().live().unwrap().has_focus(&run.ctx));
    }

    #[test]
    fn quick_switcher_fuzzy_matches_files_open_tabs_and_show_all_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let readme = dir.path().join("README.md");
        let guide = dir.path().join("docs/guide.md");
        let claude = dir.path().join(".claude/rules.md");
        let hidden = dir.path().join(".hidden.md");
        let cfg = dir.path().join("config.toml");
        let img = dir.path().join("photo.png");
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        fs::create_dir_all(dir.path().join(".claude")).unwrap();
        fs::write(&readme, "# Readme\n").unwrap();
        fs::write(&guide, "# Guide\n").unwrap();
        fs::write(&claude, "# Rules\n").unwrap();
        fs::write(&hidden, "# Secret\n").unwrap();
        fs::write(&cfg, "[font]\n").unwrap();
        fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();

        let mut run = Run::new(dir.path(), Some(readme.clone()));
        let ctrl_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);

        // Ctrl+Shift+K opens quick switcher in Files mode.
        run.key(egui::Key::K, ctrl_shift);
        assert!(run.app.palette.is_open());
        assert_eq!(run.app.palette.mode(), PaletteMode::Files);
        focus_palette_field(&mut run);
        settle_palette_files(&mut run);

        // Visible Markdown + VISIBLE_DOT_DIRS are listed; hidden/non-Markdown are not.
        assert!(run.text_rect("guide.md  docs").is_some());
        assert!(run.text_rect("rules.md  .claude").is_some());
        assert!(run.text_rect("config.toml").is_none());
        assert!(run.text_rect(".hidden.md").is_none());
        assert!(run.text_rect("photo.png").is_none());

        // Fuzzy query opens docs/guide.md in a pinned tab.
        run.frame(vec![egui::Event::Text("dgui".into())]);
        assert!(run.text_rect("guide.md  docs").is_some());
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert_eq!(run.app.tabs.len(), 2);
        assert_eq!(run.app.tab().doc.path(), Some(guide.as_path()));
        assert!(!run.app.tab().preview);

        // Reopening quick switcher puts the previously active open tab first so
        // pressing Enter switches right back to README.md.
        run.key(egui::Key::K, ctrl_shift);
        focus_palette_field(&mut run);
        settle_palette_files(&mut run);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert_eq!(run.app.tab().doc.path(), Some(readme.as_path()));

        // Toggling sidebar "All files" exposes openable plain-text files (like
        // config.toml) in the quick switcher while still excluding binaries.
        run.app.sidebar.visible = true;
        run.frame(vec![]);
        run.click_text("All files");
        assert!(run.app.browser.show_all());

        run.key(egui::Key::K, ctrl_shift);
        focus_palette_field(&mut run);
        settle_palette_files(&mut run);
        run.frame(vec![egui::Event::Text("photo".into())]);
        assert!(run.text_rect("No matching files").is_some());

        // Clear query and open config.toml.
        run.key(egui::Key::K, ctrl_shift); // closes
        run.key(egui::Key::K, ctrl_shift); // reopens empty
        focus_palette_field(&mut run);
        settle_palette_files(&mut run);
        run.frame(vec![egui::Event::Text("config.toml".into())]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert_eq!(run.app.tab().doc.path(), Some(cfg.as_path()));
        assert!(run.app.tab().is_plain_text());
        assert!(!run.app.tab().is_read_only());
    }

    #[test]
    fn quick_switcher_hash_headings_jumps_and_records_alt_left_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        let body = "# Intro\n\nFirst paragraph.\n\n## Setup\n\nSome details.\n\n### Deep Section\n\nBody.\n";
        fs::write(&path, body).unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        // Keep the outline sidebar hidden to verify headings still populate.
        run.app.layout.outline_visible = false;
        run.settle();
        let start_offset = 10;
        run.app.jump_to(start_offset);
        run.frame(vec![]);
        assert_eq!(run.app.selection().head, start_offset);

        let ctrl_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::K, ctrl_shift);
        focus_palette_field(&mut run);
        run.frame(vec![egui::Event::Text("#deep".into())]);
        assert_eq!(run.app.palette.mode(), PaletteMode::Headings);
        assert!(run.text_rect("H3  Deep Section").is_some());

        // Pressing Enter jumps to "### Deep Section" and records history.
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        let expected_offset = body.find("Deep Section").unwrap();
        assert_eq!(run.app.selection().head, expected_offset);
        assert!(run.app.tab().code.has_focus(&run.ctx));

        // Alt+Left jumps back to the previous position.
        run.key(egui::Key::ArrowLeft, egui::Modifiers::ALT);
        assert_eq!(run.app.selection().head, start_offset);

        // Switching between Commands and Files modes in place via chords.
        run.key(egui::Key::K, ctrl_shift);
        assert_eq!(run.app.palette.mode(), PaletteMode::Files);
        run.key(egui::Key::P, ctrl_shift);
        assert!(run.app.palette.is_open());
        assert_eq!(run.app.palette.mode(), PaletteMode::Commands);
        run.key(egui::Key::K, ctrl_shift);
        assert!(run.app.palette.is_open());
        assert_eq!(run.app.palette.mode(), PaletteMode::Files);
        run.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
    }

    #[test]
    fn select_paragraph_uses_ctrl_alt_p_and_palette_hands_focus_to_find_bar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("para.md");
        let body = "First para.\n\nSecond paragraph line.\n\nThird para.\n";
        fs::write(&path, body).unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let second_start = body.find("Second").unwrap();
        let second_end = second_start + "Second paragraph line.\n".len();
        run.app.jump_to(second_start + 3);
        run.frame(vec![]);

        // Ctrl+Alt+P selects the paragraph without opening the command palette.
        let ctrl_alt = egui::Modifiers::COMMAND.plus(egui::Modifiers::ALT);
        run.key(egui::Key::P, ctrl_alt);
        assert!(!run.app.palette.is_open());
        assert_eq!(run.app.selection().range(), second_start..second_end);

        // Running Find from the command palette opens Find and keeps focus in the Find field.
        let ctrl_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        run.key(egui::Key::P, ctrl_shift);
        focus_palette_field(&mut run);
        run.frame(vec![egui::Event::Text("find in this".into())]);
        run.key(egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!run.app.palette.is_open());
        assert!(run.app.find_open);
        run.frame(vec![]);
        assert!(
            run.app.tab().find.field_focused(&run.ctx),
            "find bar should keep focus after opening from the command palette"
        );
    }

    #[test]
    fn command_palette_fits_the_e2e_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        fs::write(&path, "# Title\n\nhello\n").unwrap();
        let mut run = Run::new(dir.path(), Some(path));
        let ctrl_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        let mut input = run.input(vec![shortcut(egui::Key::P, ctrl_shift)]);
        input.screen_rect = Some(egui::Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(480.0, 320.0),
        ));
        run.run(input);
        assert!(run.app.palette.is_open());
        for _ in 0..3 {
            let mut input = run.input(vec![]);
            input.screen_rect = Some(egui::Rect::from_min_max(
                egui::Pos2::ZERO,
                egui::pos2(480.0, 320.0),
            ));
            run.run(input);
        }
        assert!(run.text_rect("> Commands").is_some());
    }
}
