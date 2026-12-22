//! Rope-backed document: byte-offset edits, EditLog, UndoStack, epoch, file I/O.

pub mod diff;
mod document;
mod edit;
pub mod file;
pub mod find;
mod history;
mod log;

pub use diff::{
    DIFF_DEBOUNCE, DiffState, LineChanges, LineKind, LineMark, MarkedLine, diff_ropes, diff_str,
};
pub use document::{Document, EditError, SaveReceipt, SaveSnapshot, SaveToken};
pub use edit::{Bias, Change, Edit, LineChange, Selection};
pub use file::{DiskStamp, DiskStatus, Encoding, LineEnding, OpenError};
pub use history::{EditKind, MAX_UNDO_BYTES, MAX_UNDO_STEPS};
pub use log::EditLog;
pub use ropey::Rope;
