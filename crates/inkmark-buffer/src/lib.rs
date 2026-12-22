//! Rope-backed document: byte-offset edits, EditLog, UndoStack, epoch, file I/O.

mod document;
mod edit;
pub mod file;
pub mod find;
mod history;
mod log;

pub use document::{Document, EditError, SaveReceipt, SaveSnapshot, SaveToken};
pub use edit::{Bias, Change, Edit, LineChange, Selection};
pub use file::{DiskStamp, DiskStatus, Encoding, LineEnding, OpenError};
pub use history::EditKind;
pub use log::EditLog;
