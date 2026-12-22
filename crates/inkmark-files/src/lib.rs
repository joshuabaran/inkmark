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
    EDITABLE_TEXT_EXTENSIONS, Entry, FileKind, KNOWN_BINARY_EXTENSIONS, Kind, MARKDOWN_EXTENSIONS,
    READ_ONLY_TEXT_EXTENSIONS, VISIBLE_DOT_DIRS, file_kind, is_editable_text_name,
    is_known_binary_name, is_markdown_name, is_read_only_text_name, is_visible_dot_dir, list_dir,
};
pub use new_file::{NewFileError, create_new_file};
pub use new_folder::{NewFolderError, create_new_folder};
pub use ops::{OpError, SystemTrash, Trash, move_into, rename};
pub use root::{Launch, choose_root};
pub use search::{NoteFile, WalkResult, walk_notes, walk_notes_bounded, walk_openable_bounded};
pub use tree::{Pending, Row, Tree};
pub use watch::Watch;
