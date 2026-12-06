//! Folder tree for the file browser: what the command line opens, a lazy
//! listing of one folder, watches on the folders that are expanded, and
//! renaming, moving and trashing entries.
//! No egui here, so it can be tested on temp directories.

mod list;
mod new_file;
mod new_folder;
mod ops;
mod root;
mod search;
mod sort;
mod tree;
mod watch;

pub use list::{
    Entry, FileKind, Kind, MARKDOWN_EXTENSIONS, PREVIEW_TEXT_EXTENSIONS, file_kind,
    is_markdown_name, is_preview_text_name, list_dir,
};
pub use new_file::{NewFileError, create_new_file};
pub use new_folder::{NewFolderError, create_new_folder};
pub use ops::{OpError, SystemTrash, Trash, move_into, rename};
pub use root::{Launch, choose_root};
pub use search::{NoteFile, WalkResult, walk_notes, walk_notes_bounded};
pub use tree::{Pending, Row, Tree};
pub use watch::Watch;
