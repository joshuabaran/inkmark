use std::borrow::Cow;
use std::fmt;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ropey::Rope;

use crate::edit::{Change, Edit, LineChange, Selection};
use crate::file::{self, DiskStamp, DiskStatus, Encoding, OpenError};
use crate::history::{EditKind, History, Transaction};
use crate::log::EditLog;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    OutOfBounds { range: Range<usize>, len: usize },
    NotCharBoundary { offset: usize },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds { range, len } => {
                write!(f, "edit range {range:?} outside document of {len} bytes")
            }
            Self::NotCharBoundary { offset } => {
                write!(f, "edit offset {offset} is not on a char boundary")
            }
        }
    }
}

impl std::error::Error for EditError {}

/// Opaque marker identifying the document's history point captured by a [`SaveSnapshot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveToken(Option<u64>);

/// An immutable snapshot of a [`Document`] ready to be written on a worker thread.
///
/// Cloning the underlying rope is O(1) (shared tree nodes), so capturing this
/// on the UI thread stays well under 1 ms even for large documents.
pub struct SaveSnapshot {
    rope: Rope,
    encoding: Encoding,
    path: PathBuf,
    token: SaveToken,
}

impl fmt::Debug for SaveSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaveSnapshot")
            .field("path", &self.path)
            .field("len", &self.rope.len_bytes())
            .field("encoding", &self.encoding)
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

impl SaveSnapshot {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn token(&self) -> SaveToken {
        self.token
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    /// Writes the snapshot atomically to disk and returns the receipt to pass
    /// back to [`Document::commit_save`] on the UI thread.
    pub fn write(self) -> io::Result<SaveReceipt> {
        let stamp = file::write_atomic(&self.path, |out| {
            file::encode(&self.rope, self.encoding, out)
        })?;
        Ok(SaveReceipt {
            path: self.path,
            stamp,
            token: self.token,
        })
    }
}

/// Completed atomic write returned by [`SaveSnapshot::write`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveReceipt {
    path: PathBuf,
    stamp: DiskStamp,
    token: SaveToken,
}

impl SaveReceipt {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stamp(&self) -> DiskStamp {
        self.stamp
    }

    pub fn token(&self) -> SaveToken {
        self.token
    }
}

/// The source of truth: a rope addressed by UTF-8 byte offsets, with one
/// undo history and an epoch that bumps on every change.
pub struct Document {
    rope: Rope,
    epoch: u64,
    log: EditLog,
    history: History,
    encoding: Encoding,
    path: Option<PathBuf>,
    disk_stamp: Option<DiskStamp>,
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The text itself can be megabytes; show what identifies it.
        f.debug_struct("Document")
            .field("path", &self.path)
            .field("len", &self.len())
            .field("epoch", &self.epoch)
            .field("dirty", &self.is_dirty())
            .field("encoding", &self.encoding)
            .finish_non_exhaustive()
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::from_text("")
    }
}

impl Document {
    /// A new, unsaved document. `text` must already use `\n` line endings.
    pub fn from_text(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
            epoch: 0,
            log: EditLog::default(),
            history: History::default(),
            encoding: Encoding::default(),
            path: None,
            disk_stamp: None,
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let path = path.as_ref();
        let (rope, encoding, stamp) = file::read_regular_to_rope(path, file::MAX_FILE_BYTES)?;
        Ok(Self {
            rope,
            epoch: 0,
            log: EditLog::default(),
            history: History::default(),
            encoding,
            path: Some(path.to_path_buf()),
            disk_stamp: Some(stamp),
        })
    }

    /// Captures an immutable snapshot for writing to the current path off the
    /// UI thread. Errors with `NotFound` if the document has no path.
    pub fn prepare_save(&mut self) -> io::Result<SaveSnapshot> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))?;
        Ok(self.prepare_save_as(path))
    }

    /// Captures an immutable snapshot for writing to `path` off the UI thread.
    /// Seals the current undo step so later typing never merges into the
    /// snapshotted transaction.
    pub fn prepare_save_as(&mut self, path: impl Into<PathBuf>) -> SaveSnapshot {
        let token = SaveToken(self.history.save_token());
        SaveSnapshot {
            rope: self.rope.clone(),
            encoding: self.encoding,
            path: path.into(),
            token,
        }
    }

    /// Applies a completed [`SaveReceipt`] from [`SaveSnapshot::write`].
    /// Keeps `is_dirty()` true if edits happened after the snapshot was taken.
    pub fn commit_save(&mut self, receipt: SaveReceipt) {
        self.path = Some(receipt.path);
        self.disk_stamp = Some(receipt.stamp);
        self.history.mark_saved_at(receipt.token.0);
    }

    /// The history token at the document's current state (without sealing).
    pub fn current_save_token(&self) -> SaveToken {
        SaveToken(self.history.current_id())
    }

    /// Saves to the current path. Errors with `NotFound` if there isn't one.
    pub fn save(&mut self) -> io::Result<()> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))?;
        self.save_as(path)
    }

    pub fn save_as(&mut self, path: impl Into<PathBuf>) -> io::Result<()> {
        let receipt = self.prepare_save_as(path).write()?;
        self.commit_save(receipt);
        Ok(())
    }

    /// Sets where the next `save` writes, for a file that doesn't exist yet
    /// (if one appears there before the save, `disk_status` says so).
    pub fn set_path(&mut self, path: impl Into<PathBuf>) {
        self.path = Some(path.into());
        self.disk_stamp = None;
    }

    /// Replaces the document text and encoding with recovered swap bytes,
    /// keeping `path` and `disk_stamp`. Records a single undoable edit step
    /// that restores both text and encoding on undo.
    pub fn restore_recovered(&mut self, bytes: Vec<u8>) -> Result<(), OpenError> {
        let (text, encoding) = file::decode(bytes)?;
        let encoding_before = self.encoding;
        let edits = vec![Edit {
            range: 0..self.len(),
            insert: text,
        }];
        let inverses = self
            .apply_all(&edits)
            .expect("full-document replacement is always valid");
        self.history.record(
            edits,
            inverses,
            Selection::caret(0),
            Selection::caret(0),
            encoding_before,
            encoding,
            EditKind::Other,
            Instant::now(),
        );
        self.encoding = encoding;
        Ok(())
    }

    /// The file was renamed or moved (by us): save to `path` from now on.
    /// `was_unchanged` is whether it matched our last load or save just
    /// before the move. If so, the moved file is taken as seen (a rename
    /// changes its ctime, which isn't a change to the text); if not, the
    /// earlier change on disk is still reported.
    pub fn moved_to(&mut self, path: impl Into<PathBuf>, was_unchanged: bool) {
        let path = path.into();
        if was_unchanged {
            self.disk_stamp = DiskStamp::of(&path).ok();
        }
        self.path = Some(path);
    }

    /// Accepts the file's current on-disk state as seen ("keep my version"),
    /// so `disk_status` reports `Unchanged` until it changes again.
    pub fn acknowledge_disk_state(&mut self) -> io::Result<()> {
        if let Some(path) = &self.path {
            self.disk_stamp = match DiskStamp::of(path) {
                Ok(stamp) => Some(stamp),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
        }
        Ok(())
    }

    /// Whether the file changed on disk since we opened or saved it. With
    /// no stamp (a new file, or one acknowledged as deleted) we expect
    /// nothing at the path, so a file appearing there counts as `Modified`.
    pub fn disk_status(&self) -> io::Result<DiskStatus> {
        match (&self.path, self.disk_stamp) {
            (Some(path), Some(stamp)) => file::disk_status(path, stamp),
            (Some(path), None) => match std::fs::symlink_metadata(path) {
                Ok(_) => Ok(DiskStatus::Modified),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DiskStatus::Unchanged),
                Err(e) => Err(e),
            },
            (None, _) => Ok(DiskStatus::Unchanged),
        }
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn len(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn log(&self) -> &EditLog {
        &self.log
    }

    pub fn log_mut(&mut self) -> &mut EditLog {
        &mut self.log
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Whether this document has a recorded on-disk stamp from opening or saving.
    pub fn has_disk_stamp(&self) -> bool {
        self.disk_stamp.is_some()
    }

    /// The last on-disk stamp recorded when this document was opened or saved.
    pub fn disk_stamp(&self) -> Option<DiskStamp> {
        self.disk_stamp
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    pub fn is_dirty(&self) -> bool {
        self.history.is_dirty()
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Text in a byte range. Borrowed when it sits in one rope chunk.
    pub fn slice(&self, range: Range<usize>) -> Cow<'_, str> {
        self.rope.byte_slice(range).into()
    }

    /// Number of lines; a trailing `\n` starts one more (empty) line.
    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn byte_to_line(&self, offset: usize) -> usize {
        self.rope.byte_to_line(offset)
    }

    pub fn line_to_byte(&self, line: usize) -> usize {
        self.rope.line_to_byte(line)
    }

    /// Byte range of `line`, excluding its `\n`.
    pub fn line_range(&self, line: usize) -> Range<usize> {
        let start = self.rope.line_to_byte(line);
        let end = if line + 1 < self.line_count() {
            self.rope.line_to_byte(line + 1) - 1
        } else {
            self.len()
        };
        start..end
    }

    pub fn is_char_boundary(&self, offset: usize) -> bool {
        offset <= self.len() && self.rope.char_to_byte(self.rope.byte_to_char(offset)) == offset
    }

    /// The largest char boundary at or before `offset` (clamped to `self.len()`).
    pub fn floor_char_boundary(&self, offset: usize) -> usize {
        let at = offset.min(self.len());
        self.rope.char_to_byte(self.rope.byte_to_char(at))
    }

    /// The char boundary before `offset` (0 stays 0).
    pub fn prev_char_boundary(&self, offset: usize) -> usize {
        let c = self.rope.byte_to_char(offset);
        self.rope.char_to_byte(c.saturating_sub(1))
    }

    /// The char boundary after `offset` (end stays end).
    pub fn next_char_boundary(&self, offset: usize) -> usize {
        let c = self.rope.byte_to_char(offset);
        self.rope.char_to_byte((c + 1).min(self.rope.len_chars()))
    }

    /// Applies `edits` in order (each one's offsets are against the document
    /// as left by the previous) as a single undo step. All or nothing.
    pub fn apply(
        &mut self,
        edits: Vec<Edit>,
        selection_before: Selection,
        selection_after: Selection,
        kind: EditKind,
    ) -> Result<(), EditError> {
        self.apply_at(
            edits,
            selection_before,
            selection_after,
            kind,
            Instant::now(),
        )
    }

    /// [`apply`](Self::apply) with an explicit clock, for undo-grouping tests.
    pub fn apply_at(
        &mut self,
        edits: Vec<Edit>,
        selection_before: Selection,
        selection_after: Selection,
        kind: EditKind,
        now: Instant,
    ) -> Result<(), EditError> {
        let inverses = self.apply_all(&edits)?;
        if !edits.is_empty() {
            self.history.record(
                edits,
                inverses,
                selection_before,
                selection_after,
                self.encoding,
                self.encoding,
                kind,
                now,
            );
        }
        Ok(())
    }

    /// Ends the current typing run, e.g. when the caret is moved by hand.
    pub fn seal_undo_step(&mut self) {
        self.history.seal();
    }

    /// Undoes one step and returns the selection to restore.
    pub fn undo(&mut self) -> Option<Selection> {
        let t = self.history.pop_undo()?;
        self.apply_history_edits(t.inverses.iter().rev());
        self.encoding = t.encoding_before;
        let selection = t.selection_before;
        self.history.push_undone(t);
        Some(selection)
    }

    /// Redoes one step and returns the selection to restore.
    pub fn redo(&mut self) -> Option<Selection> {
        let t: Transaction = self.history.pop_redo()?;
        self.apply_history_edits(t.edits.iter());
        self.encoding = t.encoding_after;
        let selection = t.selection_after;
        self.history.push_done(t);
        Some(selection)
    }

    /// Applies edits from a recorded transaction without cloning them or
    /// allocating throwaway inverse strings.
    fn apply_history_edits<'a>(&mut self, edits: impl IntoIterator<Item = &'a Edit>) {
        for edit in edits {
            let (start, end, char_start, char_end) = self
                .validate_edit(edit)
                .expect("recorded history edits are valid by construction");
            let change = self.mutate_rope(start, end, char_start, char_end, &edit.insert);
            self.epoch += 1;
            self.log.push(self.epoch, change);
        }
    }

    /// Applies `edits` in order, all or nothing: the text changes first, and
    /// only once every edit has succeeded do the epoch and the edit log
    /// move, so a rolled-back batch leaves no trace views could map through.
    /// Returns the inverse of each edit, in application order.
    fn apply_all(&mut self, edits: &[Edit]) -> Result<Vec<Edit>, EditError> {
        let mut inverses = Vec::with_capacity(edits.len());
        let mut changes = Vec::with_capacity(edits.len());
        for edit in edits {
            match self.apply_text(edit) {
                Ok((inverse, change)) => {
                    inverses.push(inverse);
                    changes.push(change);
                }
                Err(e) => {
                    for inverse in inverses.iter().rev() {
                        let (start, end, char_start, char_end) = self
                            .validate_edit(inverse)
                            .expect("rollback of a just-applied edit");
                        self.mutate_rope(start, end, char_start, char_end, &inverse.insert);
                    }
                    return Err(e);
                }
            }
        }
        for change in changes {
            self.epoch += 1;
            self.log.push(self.epoch, change);
        }
        Ok(inverses)
    }

    fn validate_edit(&self, edit: &Edit) -> Result<(usize, usize, usize, usize), EditError> {
        let Range { start, end } = edit.range.clone();
        if start > end || end > self.len() {
            return Err(EditError::OutOfBounds {
                range: edit.range.clone(),
                len: self.len(),
            });
        }
        let char_start = self.rope.byte_to_char(start);
        if self.rope.char_to_byte(char_start) != start {
            return Err(EditError::NotCharBoundary { offset: start });
        }
        let char_end = if start == end {
            char_start
        } else {
            let c = self.rope.byte_to_char(end);
            if self.rope.char_to_byte(c) != end {
                return Err(EditError::NotCharBoundary { offset: end });
            }
            c
        };
        Ok((start, end, char_start, char_end))
    }

    /// Mutates the rope for a validated range and returns its change shape.
    fn mutate_rope(
        &mut self,
        start: usize,
        end: usize,
        char_start: usize,
        char_end: usize,
        insert: &str,
    ) -> Change {
        let start_line = self.rope.byte_to_line(start);
        let removed_lines = if start < end {
            self.rope.byte_to_line(end) - start_line
        } else {
            0
        };
        let lines = LineChange {
            start: start_line,
            removed: removed_lines,
            inserted: insert.matches('\n').count(),
        };
        if start < end {
            self.rope.remove(char_start..char_end);
        }
        if !insert.is_empty() {
            self.rope.insert(char_start, insert);
        }
        let new_end = start + insert.len();
        Change {
            start,
            old_end: end,
            new_end,
            lines,
        }
    }

    /// Changes the text only; returns the inverse edit and the change shape.
    fn apply_text(&mut self, edit: &Edit) -> Result<(Edit, Change), EditError> {
        let (start, end, char_start, char_end) = self.validate_edit(edit)?;
        let removed = if start < end {
            String::from(self.rope.byte_slice(start..end))
        } else {
            String::new()
        };
        let change = self.mutate_rope(start, end, char_start, char_end, &edit.insert);
        Ok((Edit::replace(start..change.new_end, removed), change))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn caret(at: usize) -> Selection {
        Selection::caret(at)
    }

    fn type_text(doc: &mut Document, at: usize, text: &str, now: Instant) {
        let mut pos = at;
        for (i, ch) in text.char_indices() {
            let t = now + Duration::from_millis(50 * i as u64);
            let next = pos + ch.len_utf8();
            doc.apply_at(
                vec![Edit::insert(pos, ch)],
                caret(pos),
                caret(next),
                EditKind::Typing,
                t,
            )
            .unwrap();
            pos = next;
        }
    }

    #[test]
    fn edits_use_byte_offsets_across_multibyte_text() {
        let mut doc = Document::from_text("héllo 日本");
        let at = "héllo ".len();
        doc.apply(
            vec![Edit::replace(at..at + "日".len(), "中")],
            caret(at),
            caret(at),
            EditKind::Other,
        )
        .unwrap();
        assert_eq!(doc.slice(0..doc.len()), "héllo 中本");
        assert_eq!(doc.epoch(), 1);
    }

    #[test]
    fn rejects_mid_char_and_out_of_bounds_and_rolls_back() {
        let mut doc = Document::from_text("é!");
        let err = doc.apply(
            vec![Edit::insert(1, "x")],
            caret(0),
            caret(0),
            EditKind::Other,
        );
        assert_eq!(err, Err(EditError::NotCharBoundary { offset: 1 }));
        let err = doc.apply(
            vec![Edit::insert(0, "ok"), Edit::delete(2..99)],
            caret(0),
            caret(0),
            EditKind::Other,
        );
        assert!(matches!(err, Err(EditError::OutOfBounds { .. })));
        assert_eq!(doc.slice(0..doc.len()), "é!");
        assert!(!doc.can_undo());
    }

    #[test]
    fn typing_coalesces_until_pause_newline_or_jump() {
        let t0 = Instant::now();
        let mut doc = Document::default();
        type_text(&mut doc, 0, "abc", t0);
        // Pause > 300 ms: new step.
        type_text(&mut doc, 3, "de", t0 + Duration::from_secs(2));
        // Newline: its own step, and it ends the run.
        type_text(&mut doc, 5, "\nf", t0 + Duration::from_millis(2100));
        assert_eq!(doc.slice(0..doc.len()), "abcde\nf");

        assert_eq!(doc.undo(), Some(caret(6)));
        assert_eq!(doc.slice(0..doc.len()), "abcde\n");
        assert_eq!(doc.undo(), Some(caret(5)));
        assert_eq!(doc.slice(0..doc.len()), "abcde");
        assert_eq!(doc.undo(), Some(caret(3)));
        assert_eq!(doc.undo(), Some(caret(0)));
        assert_eq!(doc.slice(0..doc.len()), "");
        assert_eq!(doc.undo(), None);
    }

    #[test]
    fn caret_jump_starts_a_new_step() {
        let t0 = Instant::now();
        let mut doc = Document::default();
        type_text(&mut doc, 0, "ab", t0);
        // Typing again at 0 (caret moved) within the idle window.
        doc.apply_at(
            vec![Edit::insert(0, "x")],
            caret(0),
            caret(1),
            EditKind::Typing,
            t0 + Duration::from_millis(100),
        )
        .unwrap();
        doc.undo();
        assert_eq!(doc.slice(0..doc.len()), "ab");
    }

    #[test]
    fn undo_and_redo_restore_selection() {
        let mut doc = Document::from_text("hello world");
        let before = Selection {
            anchor: 6,
            head: 11,
        };
        doc.apply(
            vec![Edit::replace(6..11, "there")],
            before,
            caret(11),
            EditKind::Other,
        )
        .unwrap();
        assert_eq!(doc.undo(), Some(before));
        assert_eq!(doc.slice(0..doc.len()), "hello world");
        assert_eq!(doc.redo(), Some(caret(11)));
        assert_eq!(doc.slice(0..doc.len()), "hello there");
        // Undo and redo are changes too: views must see them.
        assert_eq!(doc.epoch(), 3);
    }

    #[test]
    fn multi_edit_steps_undo_in_reverse() {
        let mut doc = Document::from_text("a b");
        // Wrap "b" in ** **: offsets of the second edit see the first.
        doc.apply(
            vec![Edit::insert(2, "**"), Edit::insert(5, "**")],
            caret(2),
            caret(7),
            EditKind::Other,
        )
        .unwrap();
        assert_eq!(doc.slice(0..doc.len()), "a **b**");
        doc.undo();
        assert_eq!(doc.slice(0..doc.len()), "a b");
    }

    #[test]
    fn a_failed_batch_leaves_no_epoch_or_log_entries() {
        // Regression for #17.
        let mut doc = Document::from_text("abcd");
        let err = doc.apply(
            vec![Edit::replace(1..2, "XYZ"), Edit::delete(0..99)],
            caret(2),
            caret(2),
            EditKind::Other,
        );
        assert!(matches!(err, Err(EditError::OutOfBounds { .. })));
        assert_eq!(doc.slice(0..doc.len()), "abcd");
        assert_eq!(doc.epoch(), 0);
        assert!(doc.log().is_empty());
        assert_eq!(doc.log().map_since(0, 2, crate::edit::Bias::Left), Some(2));
    }

    #[test]
    fn a_file_appearing_where_none_was_expected_is_modified() {
        // Regression for #9: a new path, and a deleted file that was dismissed.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let mut doc = Document::from_text("# mine\n");
        doc.set_path(&path);
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);
        std::fs::write(&path, "# theirs\n").unwrap();
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Modified);

        let path = dir.path().join("gone.md");
        std::fs::write(&path, "# mine\n").unwrap();
        let mut doc = Document::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Missing);
        doc.acknowledge_disk_state().unwrap();
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);
        std::fs::write(&path, "# theirs\n").unwrap();
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Modified);
    }

    #[test]
    fn dirty_tracks_the_saved_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        let mut doc = Document::default();
        assert!(!doc.is_dirty());
        let t0 = Instant::now();
        type_text(&mut doc, 0, "ab", t0);
        assert!(doc.is_dirty());
        doc.save_as(&path).unwrap();
        assert!(!doc.is_dirty());

        // Typing right after a save doesn't merge into the saved step.
        type_text(&mut doc, 2, "c", t0 + Duration::from_millis(100));
        assert!(doc.is_dirty());
        doc.undo();
        assert!(!doc.is_dirty());
        doc.undo();
        assert!(doc.is_dirty());
        doc.redo();
        assert!(!doc.is_dirty());

        // Undo past the save, then branch: the saved state is gone for good.
        doc.undo();
        type_text(&mut doc, 0, "z", t0 + Duration::from_secs(5));
        assert!(doc.is_dirty());
        doc.undo();
        assert!(doc.is_dirty());
    }

    #[test]
    fn open_save_round_trip_preserves_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.md");
        std::fs::write(&path, b"\xEF\xBB\xBF# Title\r\n\r\nBody\r\n").unwrap();

        let mut doc = Document::open(&path).unwrap();
        assert_eq!(doc.slice(0..doc.len()), "# Title\n\nBody\n");
        assert_eq!(doc.line_count(), 4);
        assert_eq!(doc.line_range(2), 9..13);
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, "More\n")],
            caret(end),
            caret(end + 5),
            EditKind::Other,
        )
        .unwrap();
        doc.save().unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"\xEF\xBB\xBF# Title\r\n\r\nBody\r\nMore\r\n"
        );
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);
    }

    #[test]
    fn open_and_save_without_edits_is_byte_identical() {
        let cases: &[(&str, &[u8])] = &[
            ("lf.md", b"# Title\n\nParagraph with UTF-8: caf\xC3\xA9.\n"),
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
            std::fs::write(&path, raw).unwrap();

            let mut doc = Document::open(&path).unwrap();
            assert!(
                !doc.is_dirty(),
                "{name}: freshly opened doc should be clean"
            );
            doc.save().unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap().as_slice(),
                *raw,
                "{name}: open + save without edits must be byte-identical"
            );
            assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);

            // An edit followed by undo and save also stays byte-identical.
            let len = doc.rope().len_bytes();
            doc.apply(
                vec![Edit::insert(len, "x")],
                Selection::caret(len),
                Selection::caret(len + 1),
                EditKind::Other,
            )
            .unwrap();
            assert!(doc.is_dirty(), "{name}: edit should mark doc dirty");
            assert!(doc.undo().is_some(), "{name}: undo should revert the edit");
            assert!(!doc.is_dirty(), "{name}: undo back to saved state is clean");
            doc.save().unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap().as_slice(),
                *raw,
                "{name}: edit + undo + save must be byte-identical"
            );
        }
    }

    #[test]
    fn changes_report_line_deltas() {
        let mut doc = Document::from_text("one\ntwo\nthree\n");
        let before = doc.epoch();
        // Replace "o\ntwo\nth" (spanning lines 0-2) with "X\nY".
        doc.apply(
            vec![Edit::replace(2..10, "X\nY")],
            caret(2),
            caret(5),
            EditKind::Other,
        )
        .unwrap();
        let change = *doc.log().changes_since(before).unwrap().next().unwrap();
        assert_eq!(
            change.lines,
            crate::edit::LineChange {
                start: 0,
                removed: 2,
                inserted: 1
            }
        );
        assert_eq!(doc.slice(0..doc.len()), "onX\nYree\n");
        assert_eq!(doc.line_count(), 4 - 2 + 1);
    }

    #[test]
    fn edit_log_maps_old_offsets_forward() {
        let mut doc = Document::from_text("# A\n\nPara\n");
        let parsed_at = doc.epoch();
        doc.apply(
            vec![Edit::insert(0, "Intro\n\n")],
            caret(0),
            caret(7),
            EditKind::Other,
        )
        .unwrap();
        let para = 5;
        let mapped = doc
            .log()
            .map_since(parsed_at, para, crate::edit::Bias::Left)
            .unwrap();
        assert_eq!(&doc.slice(mapped..mapped + 4), "Para");
    }

    #[test]
    fn debug_shows_what_identifies_the_document_not_its_text() {
        let doc = Document::from_text("secret body text");
        let shown = format!("{doc:?}");
        assert!(shown.contains("len: 16"), "{shown}");
        assert!(!shown.contains("secret"), "{shown}");
        // `unwrap_err` needs `Debug` on the success type.
        let missing = Document::open(std::path::Path::new("/nonexistent/inkmark.md"));
        let _ = missing.unwrap_err();
    }

    #[test]
    fn a_moved_file_follows_without_looking_changed() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("a.md");
        std::fs::write(&old, "one\n").unwrap();
        let mut doc = Document::open(&old).unwrap();
        let new = dir.path().join("b.md");
        std::fs::rename(&old, &new).unwrap();
        doc.moved_to(&new, true);
        assert_eq!(doc.path(), Some(new.as_path()));
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);

        // Changed on disk before the move: still reported after it.
        let mut doc = Document::open(&new).unwrap();
        std::fs::write(&new, "someone else\n").unwrap();
        let newer = dir.path().join("c.md");
        std::fs::rename(&new, &newer).unwrap();
        doc.moved_to(&newer, false);
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Modified);
    }

    #[test]
    fn open_refuses_fifo_and_dev_zero() {
        assert!(matches!(
            Document::open("/dev/zero"),
            Err(OpenError::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
        ));

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.md");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Document::open(&fifo));
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("Document::open on FIFO should return immediately without blocking");
        assert!(matches!(
            result,
            Err(OpenError::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn floor_char_boundary_lands_on_start_of_containing_char() {
        let doc = Document::from_text("aé🦀\n");
        // 'a' = 0..1, 'é' = 1..3, '🦀' = 3..7, '\n' = 7..8
        assert_eq!(doc.floor_char_boundary(0), 0);
        assert_eq!(doc.floor_char_boundary(1), 1);
        assert_eq!(doc.floor_char_boundary(2), 1);
        assert_eq!(doc.floor_char_boundary(3), 3);
        assert_eq!(doc.floor_char_boundary(4), 3);
        assert_eq!(doc.floor_char_boundary(5), 3);
        assert_eq!(doc.floor_char_boundary(6), 3);
        assert_eq!(doc.floor_char_boundary(7), 7);
        assert_eq!(doc.floor_char_boundary(8), 8);
        assert_eq!(doc.floor_char_boundary(99), 8);
    }

    #[test]
    fn has_disk_stamp_tracks_on_disk_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");

        let mut doc = Document::default();
        assert!(!doc.has_disk_stamp());

        doc.set_path(&path);
        assert!(!doc.has_disk_stamp());

        doc.save().unwrap();
        assert!(doc.has_disk_stamp());

        let mut opened = Document::open(&path).unwrap();
        assert!(opened.has_disk_stamp());

        std::fs::remove_file(&path).unwrap();
        opened.acknowledge_disk_state().unwrap();
        assert!(!opened.has_disk_stamp());
    }

    #[test]
    fn restore_recovered_preserves_path_and_stamp_updates_encoding_and_is_undoable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "disk line\n").unwrap();

        let mut doc = Document::open(&path).unwrap();
        assert!(!doc.is_dirty());
        assert!(doc.has_disk_stamp());
        assert_eq!(doc.encoding().line_ending, crate::file::LineEnding::Lf);
        assert!(!doc.encoding().bom);

        doc.restore_recovered(b"\xEF\xBB\xBFrecovered\r\ntext\r\n".to_vec())
            .unwrap();
        assert_eq!(doc.path(), Some(path.as_path()));
        assert!(doc.has_disk_stamp());
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);
        assert_eq!(doc.slice(0..doc.len()), "recovered\ntext\n");
        assert_eq!(doc.encoding().line_ending, crate::file::LineEnding::CrLf);
        assert!(doc.encoding().bom);
        assert!(doc.is_dirty());

        // Undo reverts both text and encoding back to disk state and returns to clean.
        assert!(doc.undo().is_some());
        assert_eq!(doc.slice(0..doc.len()), "disk line\n");
        assert_eq!(doc.encoding().line_ending, crate::file::LineEnding::Lf);
        assert!(!doc.encoding().bom);
        assert!(!doc.is_dirty());

        // Redo restores the recovered text, encoding, and dirty state.
        assert!(doc.redo().is_some());
        assert_eq!(doc.slice(0..doc.len()), "recovered\ntext\n");
        assert_eq!(doc.encoding().line_ending, crate::file::LineEnding::CrLf);
        assert!(doc.encoding().bom);
        assert!(doc.is_dirty());

        // Saving writes with the recovered encoding and clears dirty.
        doc.save().unwrap();
        assert!(!doc.is_dirty());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"\xEF\xBB\xBFrecovered\r\ntext\r\n"
        );
    }

    #[test]
    fn snapshot_save_preserves_dirty_when_edited_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "start\n").unwrap();

        let t0 = Instant::now();
        let mut doc = Document::open(&path).unwrap();
        type_text(&mut doc, 6, "ab", t0);
        assert!(doc.is_dirty());

        let snap = doc.prepare_save().unwrap();
        assert_eq!(doc.current_save_token(), snap.token());

        // Typing right after prepare_save (within coalesce window) starts a new
        // transaction so the snapshotted state stays intact.
        type_text(&mut doc, 8, "c", t0 + Duration::from_millis(50));
        assert_ne!(doc.current_save_token(), snap.token());

        let receipt = snap.write().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "start\nab");

        doc.commit_save(receipt);
        assert!(doc.is_dirty());
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Unchanged);

        // Undoing the in-flight edit returns to the exact saved state (clean).
        doc.undo();
        assert_eq!(doc.slice(0..doc.len()), "start\nab");
        assert!(!doc.is_dirty());
        doc.redo();
        assert!(doc.is_dirty());
    }

    #[test]
    fn snapshot_save_tracks_undo_and_branched_history_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "base\n").unwrap();

        let t0 = Instant::now();
        let mut doc = Document::open(&path).unwrap();
        type_text(&mut doc, 5, "v1", t0);
        let snap1 = doc.prepare_save().unwrap();

        // Undo while snap1 is in flight (saved state is still reachable via redo).
        doc.undo();
        let receipt1 = snap1.write().unwrap();
        doc.commit_save(receipt1);
        assert!(doc.is_dirty());
        doc.redo();
        assert!(!doc.is_dirty());

        // Now branch past the snapshotted state while snap2 is in flight.
        type_text(&mut doc, 7, "v2", t0 + Duration::from_secs(1));
        let snap2 = doc.prepare_save().unwrap();
        doc.undo();
        type_text(&mut doc, 7, "alt", t0 + Duration::from_secs(2));
        let receipt2 = snap2.write().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "base\nv1v2");

        doc.commit_save(receipt2);
        // The snapshotted transaction was dropped on branch: stays dirty even after undo.
        assert!(doc.is_dirty());
        doc.undo();
        assert!(doc.is_dirty());
    }

    #[test]
    fn snapshot_save_detects_external_write_after_rename_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "v1\n").unwrap();

        let mut doc = Document::open(&path).unwrap();
        doc.apply(
            vec![Edit::insert(3, "v2\n")],
            caret(3),
            caret(6),
            EditKind::Other,
        )
        .unwrap();
        let snap = doc.prepare_save().unwrap();
        let receipt = snap.write().unwrap();

        // Another program modifies the file after our rename, before commit_save runs.
        std::fs::write(&path, "external\n").unwrap();

        doc.commit_save(receipt);
        assert_eq!(doc.disk_status().unwrap(), DiskStatus::Modified);
    }

    #[test]
    fn document_undo_history_is_bounded_and_preserves_state() {
        let mut doc = Document::default();
        let total = crate::history::MAX_UNDO_STEPS + 5;
        for i in 0..total {
            let end = doc.len();
            doc.apply(
                vec![Edit::insert(end, "a")],
                caret(end),
                caret(end + 1),
                EditKind::Other,
            )
            .unwrap();
            assert_eq!(doc.len(), i + 1);
        }

        let mut undone = 0;
        while let Some(sel) = doc.undo() {
            undone += 1;
            assert_eq!(sel, caret(total - undone));
        }
        assert_eq!(undone, crate::history::MAX_UNDO_STEPS);
        assert_eq!(doc.len(), 5);
        assert_eq!(doc.slice(0..doc.len()), "aaaaa");
        assert!(!doc.can_undo());
        assert!(doc.is_dirty());

        let mut redone = 0;
        while let Some(sel) = doc.redo() {
            redone += 1;
            assert_eq!(sel, caret(5 + redone));
        }
        assert_eq!(redone, crate::history::MAX_UNDO_STEPS);
        assert_eq!(doc.len(), total);
    }

    #[test]
    fn undo_and_redo_record_exact_line_changes_including_lone_cr_and_multibyte() {
        let mut doc = Document::from_text("α\rβ\nγ\nδ");
        let before_apply = doc.epoch();
        let start = "α\r".len();
        let end = "α\rβ\nγ\n".len();
        doc.apply(
            vec![Edit::replace(start..end, "é\r\n🦀")],
            Selection {
                anchor: start,
                head: end,
            },
            caret(start + "é\r\n🦀".len()),
            EditKind::Other,
        )
        .unwrap();
        let apply_change = *doc
            .log()
            .changes_since(before_apply)
            .unwrap()
            .next()
            .unwrap();
        assert_eq!(
            apply_change.lines,
            crate::edit::LineChange {
                start: 0,
                removed: 2,
                inserted: 1,
            }
        );

        let before_undo = doc.epoch();
        assert_eq!(
            doc.undo(),
            Some(Selection {
                anchor: start,
                head: end,
            })
        );
        assert_eq!(doc.slice(0..doc.len()), "α\rβ\nγ\nδ");
        let undo_change = *doc
            .log()
            .changes_since(before_undo)
            .unwrap()
            .next()
            .unwrap();
        assert_eq!(
            undo_change.lines,
            crate::edit::LineChange {
                start: 0,
                removed: 1,
                inserted: 2,
            }
        );

        let before_redo = doc.epoch();
        assert_eq!(doc.redo(), Some(caret(start + "é\r\n🦀".len())));
        assert_eq!(doc.slice(0..doc.len()), "α\ré\r\n🦀δ");
        let redo_change = *doc
            .log()
            .changes_since(before_redo)
            .unwrap()
            .next()
            .unwrap();
        assert_eq!(
            redo_change.lines,
            crate::edit::LineChange {
                start: 0,
                removed: 2,
                inserted: 1,
            }
        );
    }

    #[test]
    fn open_large_bom_crlf_file_round_trips_across_read_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large_bom_crlf.md");
        // Exceed 2x the 64 KiB streaming chunk size, with multibyte UTF-8.
        let mut raw = Vec::from(b"\xEF\xBB\xBF".as_slice());
        for i in 0..6_000 {
            let line = format!("line {i:04} café 🦀\r\n");
            raw.extend_from_slice(line.as_bytes());
        }
        assert!(raw.len() > 128 * 1024);
        std::fs::write(&path, &raw).unwrap();

        let mut doc = Document::open(&path).unwrap();
        assert!(doc.encoding().bom);
        assert_eq!(doc.encoding().line_ending, crate::file::LineEnding::CrLf);
        assert!(!doc.is_dirty());
        assert_eq!(doc.line_count(), 6_001);
        assert!(!doc.slice(0..doc.len()).contains('\r'));

        doc.save().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), raw);
    }
}
