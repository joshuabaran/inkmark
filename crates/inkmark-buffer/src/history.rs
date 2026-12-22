use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::edit::{Edit, Selection};
use crate::file::Encoding;

/// Typing pauses longer than this start a new undo step.
const COALESCE_IDLE: Duration = Duration::from_millis(300);

/// Maximum number of undo steps retained in the history stack.
///
/// Consecutive typing and deleting runs coalesce into one step, so 1,000 steps
/// covers long editing sessions while preventing unbounded history growth.
pub const MAX_UNDO_STEPS: usize = 1_000;

/// Maximum edit-payload bytes retained in the undo stack (64 MiB, matching
/// [`crate::file::MAX_FILE_BYTES`]).
///
/// The newest transaction is always kept even when it alone exceeds this
/// budget so the most recent action can always be undone.
pub const MAX_UNDO_BYTES: usize = 64 * 1024 * 1024;

/// How an edit was made, which decides whether it merges into the previous undo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// Inserting typed text.
    Typing,
    /// Backspace / Delete of single characters.
    Deleting,
    /// Anything else (paste, formatting command, smart edit): always its own step.
    Other,
}

fn edits_bytes(edits: &[Edit]) -> usize {
    edits
        .iter()
        .map(|e| std::mem::size_of::<Edit>() + e.insert.len())
        .sum()
}

/// One undo step: edits applied in order, with their inverses for undo.
#[derive(Debug)]
pub(crate) struct Transaction {
    pub(crate) id: u64,
    pub(crate) edits: Vec<Edit>,
    /// Inverses in application order; undo applies them reversed.
    pub(crate) inverses: Vec<Edit>,
    pub(crate) selection_before: Selection,
    pub(crate) selection_after: Selection,
    pub(crate) encoding_before: Encoding,
    pub(crate) encoding_after: Encoding,
    /// Deterministic byte estimate of `edits` and `inverses` for eviction budgeting.
    bytes: usize,
    kind: EditKind,
    last_edit_at: Instant,
    sealed: bool,
}

#[derive(Debug)]
pub(crate) struct History {
    done: VecDeque<Transaction>,
    undone: Vec<Transaction>,
    done_bytes: usize,
    max_steps: usize,
    max_bytes: usize,
    next_id: u64,
    /// Id of the document state when `done` is empty (`None` before any
    /// eviction, or `Some(id)` of the most recently evicted transaction).
    base_id: Option<u64>,
    /// Id of the document state when the file was last saved (`None`: initial state).
    saved_id: Option<u64>,
    /// `true` once the saved state can no longer be reached via undo/redo
    /// (either overwritten on a branch or evicted past the history bound).
    saved_unreachable: bool,
}

impl Default for History {
    fn default() -> Self {
        Self::with_limits(MAX_UNDO_STEPS, MAX_UNDO_BYTES)
    }
}

impl History {
    pub(crate) fn with_limits(max_steps: usize, max_bytes: usize) -> Self {
        Self {
            done: VecDeque::new(),
            undone: Vec::new(),
            done_bytes: 0,
            max_steps: max_steps.max(1),
            max_bytes,
            next_id: 0,
            base_id: None,
            saved_id: None,
            saved_unreachable: false,
        }
    }

    /// Records applied edits, merging into the previous step if this is
    /// continued typing or deleting at the same caret.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        edits: Vec<Edit>,
        inverses: Vec<Edit>,
        selection_before: Selection,
        selection_after: Selection,
        encoding_before: Encoding,
        encoding_after: Encoding,
        kind: EditKind,
        now: Instant,
    ) {
        if !self.undone.is_empty() {
            if self.undone.iter().any(|t| Some(t.id) == self.saved_id) {
                self.saved_unreachable = true;
            }
            self.undone.clear();
        }
        let added_bytes = edits_bytes(&edits) + edits_bytes(&inverses);
        let has_newline = edits.iter().any(|e| e.insert.contains('\n'));
        if let Some(top) = self.done.back_mut()
            && !top.sealed
            && kind != EditKind::Other
            && top.kind == kind
            && top.selection_after == selection_before
            && top.encoding_after == encoding_before
            && encoding_before == encoding_after
            && now.duration_since(top.last_edit_at) <= COALESCE_IDLE
            && !has_newline
        {
            top.edits.extend(edits);
            top.inverses.extend(inverses);
            top.bytes += added_bytes;
            self.done_bytes += added_bytes;
            top.selection_after = selection_after;
            top.last_edit_at = now;
            self.evict_excess();
            return;
        }
        self.next_id += 1;
        self.done_bytes += added_bytes;
        self.done.push_back(Transaction {
            id: self.next_id,
            edits,
            inverses,
            selection_before,
            selection_after,
            encoding_before,
            encoding_after,
            bytes: added_bytes,
            kind,
            last_edit_at: now,
            // A newline ends the current typing run; other edits stand alone.
            sealed: kind == EditKind::Other || has_newline,
        });
        self.evict_excess();
    }

    /// Drops the oldest transactions from `done` while over either bound,
    /// keeping at least the newest transaction so the last edit stays undoable.
    fn evict_excess(&mut self) {
        while self.done.len() > self.max_steps
            || (self.done.len() > 1 && self.done_bytes > self.max_bytes)
        {
            let Some(oldest) = self.done.pop_front() else {
                break;
            };
            self.done_bytes = self.done_bytes.saturating_sub(oldest.bytes);
            if self.saved_id == self.base_id {
                self.saved_unreachable = true;
            }
            self.base_id = Some(oldest.id);
        }
    }

    /// Stops the current step from absorbing further edits.
    pub(crate) fn seal(&mut self) {
        if let Some(top) = self.done.back_mut() {
            top.sealed = true;
        }
    }

    pub(crate) fn pop_undo(&mut self) -> Option<Transaction> {
        let mut t = self.done.pop_back()?;
        self.done_bytes = self.done_bytes.saturating_sub(t.bytes);
        t.sealed = true;
        Some(t)
    }

    pub(crate) fn push_undone(&mut self, t: Transaction) {
        self.undone.push(t);
    }

    pub(crate) fn pop_redo(&mut self) -> Option<Transaction> {
        self.undone.pop()
    }

    pub(crate) fn push_done(&mut self, t: Transaction) {
        self.done_bytes += t.bytes;
        self.done.push_back(t);
    }

    pub(crate) fn current_id(&self) -> Option<u64> {
        self.done.back().map(|t| t.id).or(self.base_id)
    }

    pub(crate) fn save_token(&mut self) -> Option<u64> {
        self.seal();
        self.current_id()
    }

    pub(crate) fn mark_saved_at(&mut self, token: Option<u64>) {
        let reachable = token == self.base_id
            || self.done.iter().any(|t| Some(t.id) == token)
            || self.undone.iter().any(|t| Some(t.id) == token);
        self.saved_id = token;
        self.saved_unreachable = !reachable;
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.saved_unreachable || self.current_id() != self.saved_id
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.done.is_empty()
    }

    pub(crate) fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_step(history: &mut History, text: &str, kind: EditKind, now: Instant) {
        let len = text.len();
        history.record(
            vec![Edit::insert(0, text)],
            vec![Edit::delete(0..len)],
            Selection::caret(0),
            Selection::caret(len),
            Encoding::default(),
            Encoding::default(),
            kind,
            now,
        );
    }

    #[test]
    fn done_is_bounded_by_max_steps_and_tracks_dirty_state() {
        let t0 = Instant::now();
        let mut h = History::with_limits(3, usize::MAX);
        assert!(!h.is_dirty());

        // Record 5 steps: steps 1 and 2 are evicted, leaving [3, 4, 5].
        for i in 0..5 {
            record_step(
                &mut h,
                "a",
                EditKind::Other,
                t0 + Duration::from_secs(i + 1),
            );
        }
        assert_eq!(h.done.len(), 3);
        assert_eq!(h.base_id, Some(2));
        assert!(h.is_dirty());

        // Undoing all 3 retained steps cannot reach the initial clean state.
        let mut undone = 0;
        while let Some(tx) = h.pop_undo() {
            h.push_undone(tx);
            undone += 1;
        }
        assert_eq!(undone, 3);
        assert!(!h.can_undo());
        assert!(h.is_dirty());
    }

    #[test]
    fn saved_state_remains_reachable_when_saved_tx_becomes_base_and_dirty_once_passed() {
        let t0 = Instant::now();
        let mut h = History::with_limits(2, usize::MAX);

        // Step 1 saved: saved_id = Some(1).
        record_step(&mut h, "a", EditKind::Other, t0);
        let tok1 = h.save_token();
        h.mark_saved_at(tok1);
        assert!(!h.is_dirty());

        // Steps 2 and 3 evict step 1 -> base_id becomes Some(1) == saved_id.
        record_step(&mut h, "b", EditKind::Other, t0 + Duration::from_secs(1));
        record_step(&mut h, "c", EditKind::Other, t0 + Duration::from_secs(2));
        assert_eq!(h.done.len(), 2);
        assert_eq!(h.base_id, Some(1));
        assert!(h.is_dirty());

        // Undoing steps 3 and 2 returns to state 1 (the exact saved state).
        let tx3 = h.pop_undo().unwrap();
        h.push_undone(tx3);
        assert!(h.is_dirty());
        let tx2 = h.pop_undo().unwrap();
        h.push_undone(tx2);
        assert!(!h.is_dirty());

        // Redoing step 2 makes it dirty again, undoing makes it clean again.
        let tx2 = h.pop_redo().unwrap();
        h.push_done(tx2);
        assert!(h.is_dirty());
        let tx2 = h.pop_undo().unwrap();
        h.push_undone(tx2);
        assert!(!h.is_dirty());

        // Restore [2, 3], then push step 4 which evicts step 2 -> state 1 is now unreachable.
        let tx2 = h.pop_redo().unwrap();
        h.push_done(tx2);
        let tx3 = h.pop_redo().unwrap();
        h.push_done(tx3);
        record_step(&mut h, "d", EditKind::Other, t0 + Duration::from_secs(3));
        assert_eq!(h.base_id, Some(2));
        while let Some(tx) = h.pop_undo() {
            h.push_undone(tx);
        }
        assert!(h.is_dirty());
    }

    #[test]
    fn in_flight_save_token_respects_eviction_past_base() {
        let t0 = Instant::now();
        let mut h = History::with_limits(2, usize::MAX);

        // Snapshot initial clean state (token = None), then evict step 1.
        let initial_tok = h.save_token();
        assert_eq!(initial_tok, None);
        record_step(&mut h, "a", EditKind::Other, t0);
        record_step(&mut h, "b", EditKind::Other, t0 + Duration::from_secs(1));
        record_step(&mut h, "c", EditKind::Other, t0 + Duration::from_secs(2));
        h.mark_saved_at(initial_tok);
        assert!(h.is_dirty());
        while let Some(tx) = h.pop_undo() {
            h.push_undone(tx);
        }
        assert!(h.is_dirty());

        // Snapshot step 4, then push steps 5 and 6 so step 4 becomes base_id.
        let mut h = History::with_limits(2, usize::MAX);
        record_step(&mut h, "a", EditKind::Other, t0);
        let tok1 = h.save_token();
        record_step(&mut h, "b", EditKind::Other, t0 + Duration::from_secs(1));
        record_step(&mut h, "c", EditKind::Other, t0 + Duration::from_secs(2));
        h.mark_saved_at(tok1);
        assert!(h.is_dirty());
        while let Some(tx) = h.pop_undo() {
            h.push_undone(tx);
        }
        assert!(!h.is_dirty());
    }

    #[test]
    fn done_is_bounded_by_max_bytes_while_keeping_latest_step() {
        let t0 = Instant::now();
        let mut h = History::with_limits(100, 256);

        // Two small steps fit within 256 bytes.
        record_step(&mut h, "short", EditKind::Other, t0);
        record_step(&mut h, "step", EditKind::Other, t0 + Duration::from_secs(1));
        assert_eq!(h.done.len(), 2);

        // A single step larger than max_bytes evicts older steps but stays undoable.
        let big = "x".repeat(512);
        record_step(&mut h, &big, EditKind::Other, t0 + Duration::from_secs(2));
        assert_eq!(h.done.len(), 1);
        assert!(h.can_undo());

        // A follow-up small step pushes total bytes over 256 and evicts the oversized step.
        record_step(
            &mut h,
            "after",
            EditKind::Other,
            t0 + Duration::from_secs(3),
        );
        assert_eq!(h.done.len(), 1);
        assert!(h.done_bytes <= 256);
    }

    #[test]
    fn coalescing_evicts_older_steps_when_byte_budget_is_exceeded() {
        let t0 = Instant::now();
        let mut h = History::with_limits(100, 300);

        record_step(&mut h, &"a".repeat(80), EditKind::Other, t0);
        assert_eq!(h.done.len(), 1);

        let mut pos = 0;
        for i in 0..8 {
            let chunk = "b".repeat(20);
            let next = pos + chunk.len();
            h.record(
                vec![Edit::insert(pos, chunk)],
                vec![Edit::delete(pos..next)],
                Selection::caret(pos),
                Selection::caret(next),
                Encoding::default(),
                Encoding::default(),
                EditKind::Typing,
                t0 + Duration::from_millis(20 * (i + 1)),
            );
            pos = next;
        }
        // Coalesced typing grew over the byte budget and evicted the older step.
        assert_eq!(h.done.len(), 1);
    }
}
