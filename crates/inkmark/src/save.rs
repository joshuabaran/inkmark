//! Background save worker and per-window save queue.
//!
//! Saves run sequentially on a single lazily-spawned worker thread so
//! overlapping writes never race on the same path and the UI thread only pays
//! for an O(1) rope snapshot plus channel handoff.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui;
use inkmark_buffer::{DiskStamp, DiskStatus, Rope, SaveReceipt, SaveSnapshot, SaveToken};

use crate::same_file;

/// Idle pause after the last edit before opt-in autosave writes a dirty file.
pub(crate) const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Fallback repaint delay when an overdue autosave waits on an in-flight save.
pub(crate) const AUTOSAVE_BUSY_RETRY: Duration = Duration::from_millis(100);

/// On-disk conflict guard applied right before writing a [`SaveRequest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConflictCheck {
    /// Do not re-check the on-disk stamp before writing (e.g. Save As to a
    /// different path, or recreating a missing file).
    None,
    /// Waiting for an earlier pending save to the same `(tab_id, doc_gen, path)`
    /// to finish and supply its receipt stamp before this write proceeds.
    AfterPriorSave,
    /// Refuse to overwrite if `disk_status(path, stamp)` reports `Modified`.
    ExpectedStamp(DiskStamp),
    /// Refuse to overwrite if `disk_status(path, stamp)` reports `Modified`
    /// or `Missing` (used by autosave so external deletions aren't silently
    /// recreated).
    ExpectedPresent(DiskStamp),
    /// Refuse to overwrite if anything already exists at `path` (used by
    /// autosave for a file path with no on-disk stamp yet).
    ExpectedAbsent,
}

impl ConflictCheck {
    /// Keeps the stricter check when coalescing a newer request (`other`) onto
    /// an already-queued request (`self`) for the same target path.
    ///
    /// `AfterPriorSave` on `self` stays `AfterPriorSave` because an in-flight
    /// save to this path will supply the fresh receipt stamp; `AfterPriorSave`
    /// on `other` only means `other` was waiting on `self`, so `self`'s check
    /// still applies.
    fn stricter(self, other: Self) -> Self {
        match (self, other) {
            (Self::AfterPriorSave, _) => Self::AfterPriorSave,
            (existing, Self::AfterPriorSave) => existing,
            (Self::None, rhs) => rhs,
            (lhs, Self::None) => lhs,
            (Self::ExpectedStamp(_), Self::ExpectedPresent(stamp)) => Self::ExpectedPresent(stamp),
            (Self::ExpectedStamp(_), Self::ExpectedAbsent) => Self::ExpectedAbsent,
            (lhs, _) => lhs,
        }
    }
}

pub(crate) enum SaveResult {
    Saved { receipt: SaveReceipt, rope: Rope },
    DiskChanged,
    DiskMissing,
    Err(io::Error),
}

pub(crate) struct SaveRequest {
    pub(crate) tab_id: u64,
    pub(crate) doc_gen: u64,
    pub(crate) epoch: u64,
    pub(crate) save_as: bool,
    pub(crate) conflict_check: ConflictCheck,
    pub(crate) snapshot: SaveSnapshot,
}

pub(crate) struct SaveOutcome {
    pub(crate) tab_id: u64,
    pub(crate) doc_gen: u64,
    pub(crate) epoch: u64,
    pub(crate) save_as: bool,
    pub(crate) path: PathBuf,
    pub(crate) token: SaveToken,
    pub(crate) result: SaveResult,
}

struct InFlight {
    tab_id: u64,
    doc_gen: u64,
    epoch: u64,
    save_as: bool,
    path: PathBuf,
    token: SaveToken,
}

struct Worker {
    jobs: Option<Sender<SaveRequest>>,
    outcomes: Receiver<SaveOutcome>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Closing `jobs` lets the worker finish its current write and exit cleanly.
        drop(self.jobs.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
type WriteFn = Box<dyn FnMut(SaveSnapshot) -> io::Result<SaveReceipt> + Send + 'static>;

/// Per-window background save queue.
///
/// Dropping a `SaveQueue` flushes any in-flight and queued saves so accepted
/// writes are not silently lost; callers that need receipts or error handling
/// should call [`SaveQueue::flush`] explicitly beforehand.
pub(crate) struct SaveQueue {
    ctx: egui::Context,
    worker: Option<Worker>,
    in_flight: Option<InFlight>,
    queued: VecDeque<SaveRequest>,
    ready: VecDeque<SaveOutcome>,
    #[cfg(test)]
    writer: Option<WriteFn>,
}

impl Drop for SaveQueue {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl SaveQueue {
    pub(crate) fn new(ctx: egui::Context) -> Self {
        Self {
            ctx,
            worker: None,
            in_flight: None,
            queued: VecDeque::new(),
            ready: VecDeque::new(),
            #[cfg(test)]
            writer: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_writer(
        &mut self,
        writer: impl FnMut(SaveSnapshot) -> io::Result<SaveReceipt> + Send + 'static,
    ) {
        self.worker = None;
        self.writer = Some(Box::new(writer));
    }

    pub(crate) fn enqueue(&mut self, mut req: SaveRequest) {
        if self.in_flight.is_none() {
            if req.conflict_check == ConflictCheck::AfterPriorSave {
                if let Some(prior) = self.ready.iter().rev().find(|r| {
                    r.tab_id == req.tab_id
                        && r.doc_gen == req.doc_gen
                        && same_file(&r.path, req.snapshot.path())
                }) {
                    match &prior.result {
                        SaveResult::Saved { receipt, .. } => {
                            req.conflict_check = ConflictCheck::ExpectedStamp(receipt.stamp());
                        }
                        SaveResult::DiskChanged | SaveResult::DiskMissing | SaveResult::Err(_) => {
                            return;
                        }
                    }
                } else {
                    req.conflict_check = ConflictCheck::None;
                }
            }
            self.dispatch(req);
            return;
        }
        // Coalesce repeated saves for the same tab and target path while the
        // worker is busy so spamming Ctrl+S writes at most one follow-up.
        if let Some(last) = self
            .queued
            .iter_mut()
            .rev()
            .find(|q| q.tab_id == req.tab_id)
        {
            if last.doc_gen == req.doc_gen && same_file(last.snapshot.path(), req.snapshot.path()) {
                last.snapshot = req.snapshot;
                last.epoch = req.epoch;
                last.save_as |= req.save_as;
                last.conflict_check = last.conflict_check.stricter(req.conflict_check);
                return;
            }
        } else if let Some(active) = &mut self.in_flight
            && active.tab_id == req.tab_id
            && active.doc_gen == req.doc_gen
            && active.token == req.snapshot.token()
            && same_file(&active.path, req.snapshot.path())
        {
            active.save_as |= req.save_as;
            return;
        }
        self.queued.push_back(req);
    }

    pub(crate) fn poll(&mut self) -> Vec<SaveOutcome> {
        let mut out: Vec<SaveOutcome> = self.ready.drain(..).collect();
        while let Some(worker) = &self.worker {
            match worker.outcomes.try_recv() {
                Ok(mut outcome) => {
                    self.handle_completed(&mut outcome);
                    out.push(outcome);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    if let Some(meta) = self.in_flight.take() {
                        let mut outcome = disconnected_outcome(meta);
                        self.handle_completed(&mut outcome);
                        out.push(outcome);
                    } else {
                        self.dispatch_next();
                    }
                    break;
                }
            }
        }
        out.extend(self.ready.drain(..));
        out
    }

    /// Blocks until every in-flight and queued save finishes, returning all
    /// completed outcomes in FIFO order. Returns immediately when idle.
    pub(crate) fn flush(&mut self) -> Vec<SaveOutcome> {
        let mut out: Vec<SaveOutcome> = self.ready.drain(..).collect();
        while self.in_flight.is_some() || !self.queued.is_empty() {
            if self.in_flight.is_none() {
                self.dispatch_next();
                out.extend(self.ready.drain(..));
                if self.in_flight.is_none() {
                    continue;
                }
            }
            let received = match &self.worker {
                Some(worker) => worker.outcomes.recv(),
                None => break,
            };
            match received {
                Ok(mut outcome) => {
                    self.handle_completed(&mut outcome);
                    out.push(outcome);
                    out.extend(self.ready.drain(..));
                }
                Err(_) => {
                    self.worker = None;
                    if let Some(meta) = self.in_flight.take() {
                        let mut outcome = disconnected_outcome(meta);
                        self.handle_completed(&mut outcome);
                        out.push(outcome);
                    } else {
                        self.dispatch_next();
                    }
                    out.extend(self.ready.drain(..));
                }
            }
        }
        out.extend(self.ready.drain(..));
        out
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.in_flight.is_some() || !self.queued.is_empty() || !self.ready.is_empty()
    }

    pub(crate) fn is_saving(&self, tab_id: u64) -> bool {
        self.in_flight.as_ref().is_some_and(|m| m.tab_id == tab_id)
            || self.queued.iter().any(|q| q.tab_id == tab_id)
            || self.ready.iter().any(|r| r.tab_id == tab_id)
    }

    /// Every `(tab_id, path)` currently in flight, queued, or awaiting commit.
    pub(crate) fn pending_targets(&self) -> impl Iterator<Item = (u64, &Path)> {
        self.in_flight
            .iter()
            .map(|m| (m.tab_id, m.path.as_path()))
            .chain(self.queued.iter().map(|q| (q.tab_id, q.snapshot.path())))
            .chain(self.ready.iter().map(|r| (r.tab_id, r.path.as_path())))
    }

    pub(crate) fn is_saving_path(&self, tab_id: u64, path: &Path) -> bool {
        self.pending_targets()
            .any(|(id, p)| id == tab_id && same_file(p, path))
    }

    pub(crate) fn latest_pending_for(&self, tab_id: u64) -> Option<(u64, &Path, SaveToken)> {
        if let Some(q) = self.queued.iter().rev().find(|q| q.tab_id == tab_id) {
            return Some((q.doc_gen, q.snapshot.path(), q.snapshot.token()));
        }
        if let Some(m) = self.in_flight.as_ref().filter(|m| m.tab_id == tab_id) {
            return Some((m.doc_gen, &m.path, m.token));
        }
        if let Some(r) = self.ready.iter().rev().find(|r| r.tab_id == tab_id) {
            return Some((r.doc_gen, &r.path, r.token));
        }
        None
    }

    /// Most recent pending target path for `tab_id` at `doc_gen`, used so a
    /// follow-up `Ctrl+S` targets the same file as an in-flight `Save As`.
    pub(crate) fn pending_path_for_gen(&self, tab_id: u64, doc_gen: u64) -> Option<&Path> {
        self.latest_pending_for(tab_id)
            .filter(|(gen_id, _, _)| *gen_id == doc_gen)
            .map(|(_, path, _)| path)
    }

    pub(crate) fn covers(&self, tab_id: u64, doc_gen: u64, token: SaveToken) -> bool {
        self.latest_pending_for(tab_id)
            .is_some_and(|(gen_id, _, tok)| gen_id == doc_gen && tok == token)
    }

    fn apply_post_outcome(&mut self, outcome: &SaveOutcome) {
        match &outcome.result {
            SaveResult::Saved { receipt, .. } => {
                // Propagate the just-written stamp to the next queued save to
                // the same target so an external write landing in the meantime
                // is detected instead of silently overwritten.
                let stamp = receipt.stamp();
                if let Some(next_same) = self.queued.iter_mut().find(|q| {
                    q.tab_id == outcome.tab_id
                        && q.doc_gen == outcome.doc_gen
                        && q.conflict_check == ConflictCheck::AfterPriorSave
                        && same_file(q.snapshot.path(), &outcome.path)
                }) {
                    next_same.conflict_check = ConflictCheck::ExpectedStamp(stamp);
                }
            }
            SaveResult::DiskChanged | SaveResult::DiskMissing | SaveResult::Err(_) => {
                // Drop queued retries to the same failing/conflicting target
                // path, keeping any queued Save As to a different path or
                // another tab.
                self.queued.retain(|q| {
                    !(q.tab_id == outcome.tab_id
                        && q.doc_gen == outcome.doc_gen
                        && same_file(q.snapshot.path(), &outcome.path))
                });
            }
        }
    }

    fn handle_completed(&mut self, outcome: &mut SaveOutcome) {
        if let Some(meta) = self.in_flight.take() {
            outcome.save_as |= meta.save_as;
        }
        self.apply_post_outcome(outcome);
        self.dispatch_next();
    }

    fn dispatch_next(&mut self) {
        if self.in_flight.is_none()
            && let Some(next) = self.queued.pop_front()
        {
            self.dispatch(next);
        }
    }

    fn dispatch(&mut self, req: SaveRequest) {
        if self.worker.is_none() && !self.spawn_worker() {
            self.run_inline(req);
            return;
        }
        let meta = InFlight {
            tab_id: req.tab_id,
            doc_gen: req.doc_gen,
            epoch: req.epoch,
            save_as: req.save_as,
            path: req.snapshot.path().to_path_buf(),
            token: req.snapshot.token(),
        };
        let send_res = self
            .worker
            .as_ref()
            .and_then(|w| w.jobs.as_ref())
            .expect("worker spawned")
            .send(req);
        match send_res {
            Ok(()) => self.in_flight = Some(meta),
            Err(mpsc::SendError(req)) => {
                self.worker = None;
                if self.spawn_worker()
                    && let Some(jobs) = self.worker.as_ref().and_then(|w| w.jobs.as_ref())
                {
                    match jobs.send(req) {
                        Ok(()) => self.in_flight = Some(meta),
                        Err(mpsc::SendError(req)) => {
                            self.worker = None;
                            self.run_inline(req);
                        }
                    }
                } else {
                    self.run_inline(req);
                }
            }
        }
    }

    fn spawn_worker(&mut self) -> bool {
        let (jobs_tx, jobs_rx) = mpsc::channel::<SaveRequest>();
        let (done_tx, done_rx) = mpsc::channel::<SaveOutcome>();
        let ctx = self.ctx.clone();
        #[cfg(test)]
        let mut custom_writer = self.writer.take();
        let spawned = thread::Builder::new()
            .name("inkmark-save".into())
            .spawn(move || {
                while let Ok(job) = jobs_rx.recv() {
                    #[cfg(test)]
                    let outcome = execute_save(job, custom_writer.as_mut());
                    #[cfg(not(test))]
                    let outcome = execute_save(job);
                    let _ = done_tx.send(outcome);
                    ctx.request_repaint();
                }
            });
        match spawned {
            Ok(handle) => {
                self.worker = Some(Worker {
                    jobs: Some(jobs_tx),
                    outcomes: done_rx,
                    handle: Some(handle),
                });
                true
            }
            Err(_) => false,
        }
    }

    fn run_inline(&mut self, req: SaveRequest) {
        #[cfg(test)]
        let outcome = execute_save(req, self.writer.as_mut());
        #[cfg(not(test))]
        let outcome = execute_save(req);
        self.apply_post_outcome(&outcome);
        self.ready.push_back(outcome);
        self.ctx.request_repaint();
    }
}

fn execute_save(job: SaveRequest, #[cfg(test)] custom_writer: Option<&mut WriteFn>) -> SaveOutcome {
    let path = job.snapshot.path().to_path_buf();
    let token = job.snapshot.token();
    let precheck = match job.conflict_check {
        ConflictCheck::None | ConflictCheck::AfterPriorSave => None,
        ConflictCheck::ExpectedStamp(stamp) => {
            match inkmark_buffer::file::disk_status(&path, stamp) {
                Ok(DiskStatus::Modified) => Some(SaveResult::DiskChanged),
                _ => None,
            }
        }
        ConflictCheck::ExpectedPresent(stamp) => {
            match inkmark_buffer::file::disk_status(&path, stamp) {
                Ok(DiskStatus::Modified) => Some(SaveResult::DiskChanged),
                Ok(DiskStatus::Missing) => Some(SaveResult::DiskMissing),
                Ok(DiskStatus::Unchanged) => None,
                Err(e) => Some(SaveResult::Err(e)),
            }
        }
        ConflictCheck::ExpectedAbsent => match fs::symlink_metadata(&path) {
            Ok(_) => Some(SaveResult::DiskChanged),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => Some(SaveResult::Err(e)),
        },
    };
    let result = match precheck {
        Some(early) => early,
        None => {
            let rope = job.snapshot.rope().clone();
            #[cfg(test)]
            let res = match custom_writer {
                Some(w) => w(job.snapshot),
                None => job.snapshot.write(),
            };
            #[cfg(not(test))]
            let res = job.snapshot.write();
            match res {
                Ok(receipt) => SaveResult::Saved { receipt, rope },
                Err(e) => SaveResult::Err(e),
            }
        }
    };
    SaveOutcome {
        tab_id: job.tab_id,
        doc_gen: job.doc_gen,
        epoch: job.epoch,
        save_as: job.save_as,
        path,
        token,
        result,
    }
}

fn disconnected_outcome(meta: InFlight) -> SaveOutcome {
    SaveOutcome {
        tab_id: meta.tab_id,
        doc_gen: meta.doc_gen,
        epoch: meta.epoch,
        save_as: meta.save_as,
        path: meta.path,
        token: meta.token,
        result: SaveResult::Err(io::Error::other("save worker exited unexpectedly")),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use inkmark_buffer::{Document, Edit, EditKind, Selection};

    use super::*;

    #[test]
    fn coalesces_overlapping_saves_for_same_tab_and_preserves_fifo_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "v0").unwrap();

        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(gate_rx));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));

        let mut queue = SaveQueue::new(egui::Context::default());
        {
            let gate_rx = Arc::clone(&gate_rx);
            let writes = Arc::clone(&writes);
            let mut first = true;
            queue.set_writer(move |snap| {
                if first {
                    first = false;
                    let _ = gate_rx.lock().unwrap().recv();
                }
                let receipt = snap.write()?;
                writes
                    .lock()
                    .unwrap()
                    .push(std::fs::read_to_string(receipt.path()).unwrap());
                Ok(receipt)
            });
        }

        let mut doc = Document::open(&path).unwrap();
        // Save #1 ("v0-1") enters worker and blocks on gate.
        doc.apply(
            vec![Edit::insert(2, "-1")],
            Selection::caret(2),
            Selection::caret(4),
            EditKind::Other,
        )
        .unwrap();
        let snap1 = doc.prepare_save().unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::None,
            snapshot: snap1,
        });
        assert!(queue.is_saving(1));

        // Save #2 ("v0-1-2") queues behind #1.
        doc.apply(
            vec![Edit::insert(4, "-2")],
            Selection::caret(4),
            Selection::caret(6),
            EditKind::Other,
        )
        .unwrap();
        let snap2 = doc.prepare_save().unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::AfterPriorSave,
            snapshot: snap2,
        });

        // Save #3 ("v0-1-2-3") coalesces over queued #2!
        doc.apply(
            vec![Edit::insert(6, "-3")],
            Selection::caret(6),
            Selection::caret(8),
            EditKind::Other,
        )
        .unwrap();
        let snap3 = doc.prepare_save().unwrap();
        let tok3 = snap3.token();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::AfterPriorSave,
            snapshot: snap3,
        });
        assert!(queue.covers(1, 0, tok3));

        // Release gate and flush: only #1 and #3 should have written.
        gate_tx.send(()).unwrap();
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 2);
        for outcome in outcomes {
            match outcome.result {
                SaveResult::Saved { receipt, .. } => doc.commit_save(receipt),
                _ => panic!("expected Saved"),
            }
        }
        assert!(!queue.has_pending());
        assert!(!doc.is_dirty());
        assert_eq!(*writes.lock().unwrap(), vec!["v0-1", "v0-1-2-3"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v0-1-2-3");
    }

    #[test]
    fn in_flight_same_token_dedupe_preserves_save_as_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "v0").unwrap();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writes = Arc::new(Mutex::new(0usize));

        let mut queue = SaveQueue::new(egui::Context::default());
        {
            let writes = Arc::clone(&writes);
            queue.set_writer(move |snap| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                *writes.lock().unwrap() += 1;
                snap.write()
            });
        }

        let mut doc = Document::open(&path).unwrap();
        doc.apply(
            vec![Edit::insert(2, "-1")],
            Selection::caret(2),
            Selection::caret(4),
            EditKind::Other,
        )
        .unwrap();

        // Normal save enters worker.
        let snap1 = doc.prepare_save().unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::None,
            snapshot: snap1,
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        // Same-token Save As to the same path while save #1 is in flight must
        // dedupe the write yet preserve `save_as: true` on the outcome.
        let snap2 = doc.prepare_save_as(path.clone());
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: true,
            conflict_check: ConflictCheck::AfterPriorSave,
            snapshot: snap2,
        });

        release_tx.send(()).unwrap();
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(*writes.lock().unwrap(), 1);
        assert!(outcomes[0].save_as);
        assert!(matches!(outcomes[0].result, SaveResult::Saved { .. }));
    }

    #[test]
    fn disconnected_worker_drops_same_path_queued_retries_and_keeps_other_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.md");
        let path_b = dir.path().join("b.md");
        std::fs::write(&path_a, "a0").unwrap();
        std::fs::write(&path_b, "b0").unwrap();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let mut queue = SaveQueue::new(egui::Context::default());
        queue.set_writer(move |_snap| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            panic!("simulated worker crash");
        });

        let mut doc_a = Document::open(&path_a).unwrap();
        doc_a
            .apply(
                vec![Edit::insert(2, "-1")],
                Selection::caret(2),
                Selection::caret(4),
                EditKind::Other,
            )
            .unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc_a.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::None,
            snapshot: doc_a.prepare_save().unwrap(),
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        // Queue a follow-up to the same path A (must be dropped on disconnect)
        // and a save to path B (must still execute on a freshly spawned worker).
        doc_a
            .apply(
                vec![Edit::insert(4, "-2")],
                Selection::caret(4),
                Selection::caret(6),
                EditKind::Other,
            )
            .unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc_a.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::AfterPriorSave,
            snapshot: doc_a.prepare_save().unwrap(),
        });

        let mut doc_b = Document::open(&path_b).unwrap();
        doc_b
            .apply(
                vec![Edit::insert(2, "-ok")],
                Selection::caret(2),
                Selection::caret(5),
                EditKind::Other,
            )
            .unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 2,
            doc_gen: 0,
            epoch: doc_b.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::None,
            snapshot: doc_b.prepare_save().unwrap(),
        });

        release_tx.send(()).unwrap();
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].tab_id, 1);
        assert!(matches!(outcomes[0].result, SaveResult::Err(_)));
        assert_eq!(outcomes[1].tab_id, 2);
        assert!(matches!(outcomes[1].result, SaveResult::Saved { .. }));
        assert_eq!(std::fs::read_to_string(&path_a).unwrap(), "a0");
        assert_eq!(std::fs::read_to_string(&path_b).unwrap(), "b0-ok");
    }

    #[test]
    fn drop_flushes_queued_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "v0").unwrap();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let mut doc = Document::open(&path).unwrap();
        {
            let mut queue = SaveQueue::new(egui::Context::default());
            let mut first = true;
            queue.set_writer(move |snap| {
                if first {
                    first = false;
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                snap.write()
            });

            doc.apply(
                vec![Edit::insert(2, "-1")],
                Selection::caret(2),
                Selection::caret(4),
                EditKind::Other,
            )
            .unwrap();
            queue.enqueue(SaveRequest {
                tab_id: 1,
                doc_gen: 0,
                epoch: doc.epoch(),
                save_as: false,
                conflict_check: ConflictCheck::None,
                snapshot: doc.prepare_save().unwrap(),
            });
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();

            doc.apply(
                vec![Edit::insert(4, "-2")],
                Selection::caret(4),
                Selection::caret(6),
                EditKind::Other,
            )
            .unwrap();
            queue.enqueue(SaveRequest {
                tab_id: 1,
                doc_gen: 0,
                epoch: doc.epoch(),
                save_as: false,
                conflict_check: ConflictCheck::AfterPriorSave,
                snapshot: doc.prepare_save().unwrap(),
            });

            thread::spawn(move || {
                thread::sleep(std::time::Duration::from_millis(20));
                let _ = release_tx.send(());
            });
            // Dropping `queue` without explicit `flush()` must drain queued work.
        }

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v0-1-2");
    }

    #[test]
    fn expected_present_rejects_external_modification_and_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "v0").unwrap();

        let mut doc = Document::open(&path).unwrap();
        let stamp = doc.disk_stamp().unwrap();
        doc.apply(
            vec![Edit::insert(2, "-edit")],
            Selection::caret(2),
            Selection::caret(7),
            EditKind::Other,
        )
        .unwrap();

        let mut queue = SaveQueue::new(egui::Context::default());

        // External modification: must return DiskChanged and preserve external bytes.
        std::fs::write(&path, "external").unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::ExpectedPresent(stamp),
            snapshot: doc.prepare_save().unwrap(),
        });
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].result, SaveResult::DiskChanged));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");

        // External deletion: must return DiskMissing without recreating the file.
        std::fs::remove_file(&path).unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::ExpectedPresent(stamp),
            snapshot: doc.prepare_save().unwrap(),
        });
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].result, SaveResult::DiskMissing));
        assert!(!path.exists());
    }

    #[test]
    fn expected_absent_rejects_existing_file_and_writes_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.md");

        let mut doc = Document::default();
        doc.set_path(&path);
        doc.apply(
            vec![Edit::insert(0, "draft")],
            Selection::caret(0),
            Selection::caret(5),
            EditKind::Other,
        )
        .unwrap();

        let mut queue = SaveQueue::new(egui::Context::default());

        // If a file already appeared at `path`, ExpectedAbsent refuses to overwrite it.
        std::fs::write(&path, "external").unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::ExpectedAbsent,
            snapshot: doc.prepare_save().unwrap(),
        });
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].result, SaveResult::DiskChanged));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");

        // When absent, ExpectedAbsent writes normally.
        std::fs::remove_file(&path).unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: doc.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::ExpectedAbsent,
            snapshot: doc.prepare_save().unwrap(),
        });
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].result, SaveResult::Saved { .. }));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "draft");
    }

    #[test]
    fn coalescing_keeps_stricter_conflict_check_and_updates_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let blocker_path = dir.path().join("blocker.md");
        let target_path = dir.path().join("target.md");
        std::fs::write(&blocker_path, "blk0").unwrap();
        std::fs::write(&target_path, "tgt0").unwrap();

        let mut blocker = Document::open(&blocker_path).unwrap();
        let mut target = Document::open(&target_path).unwrap();
        let stamp = target.disk_stamp().unwrap();

        // Unit-check strictness lattice, including AfterPriorSave preservation.
        assert_eq!(
            ConflictCheck::None.stricter(ConflictCheck::ExpectedStamp(stamp)),
            ConflictCheck::ExpectedStamp(stamp)
        );
        assert_eq!(
            ConflictCheck::ExpectedStamp(stamp).stricter(ConflictCheck::ExpectedPresent(stamp)),
            ConflictCheck::ExpectedPresent(stamp)
        );
        assert_eq!(
            ConflictCheck::ExpectedPresent(stamp).stricter(ConflictCheck::ExpectedStamp(stamp)),
            ConflictCheck::ExpectedPresent(stamp)
        );
        assert_eq!(
            ConflictCheck::ExpectedPresent(stamp).stricter(ConflictCheck::None),
            ConflictCheck::ExpectedPresent(stamp)
        );
        assert_eq!(
            ConflictCheck::ExpectedAbsent.stricter(ConflictCheck::None),
            ConflictCheck::ExpectedAbsent
        );
        assert_eq!(
            ConflictCheck::AfterPriorSave.stricter(ConflictCheck::ExpectedPresent(stamp)),
            ConflictCheck::AfterPriorSave
        );
        assert_eq!(
            ConflictCheck::ExpectedStamp(stamp).stricter(ConflictCheck::AfterPriorSave),
            ConflictCheck::ExpectedStamp(stamp)
        );

        // End-to-end: block worker on tab 1, enqueue tab 2 with ExpectedStamp,
        // coalesce a newer edit with ExpectedPresent, then delete target.md.
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let mut queue = SaveQueue::new(egui::Context::default());
        let mut first = true;
        queue.set_writer(move |snap| {
            if first {
                first = false;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            snap.write()
        });

        blocker
            .apply(
                vec![Edit::insert(4, "-1")],
                Selection::caret(4),
                Selection::caret(6),
                EditKind::Other,
            )
            .unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 1,
            doc_gen: 0,
            epoch: blocker.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::None,
            snapshot: blocker.prepare_save().unwrap(),
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        target
            .apply(
                vec![Edit::insert(4, "-1")],
                Selection::caret(4),
                Selection::caret(6),
                EditKind::Other,
            )
            .unwrap();
        queue.enqueue(SaveRequest {
            tab_id: 2,
            doc_gen: 0,
            epoch: target.epoch(),
            save_as: false,
            conflict_check: ConflictCheck::ExpectedStamp(stamp),
            snapshot: target.prepare_save().unwrap(),
        });

        target
            .apply(
                vec![Edit::insert(6, "-2")],
                Selection::caret(6),
                Selection::caret(8),
                EditKind::Other,
            )
            .unwrap();
        let expected_epoch = target.epoch();
        queue.enqueue(SaveRequest {
            tab_id: 2,
            doc_gen: 0,
            epoch: expected_epoch,
            save_as: false,
            conflict_check: ConflictCheck::ExpectedPresent(stamp),
            snapshot: target.prepare_save().unwrap(),
        });

        std::fs::remove_file(&target_path).unwrap();
        release_tx.send(()).unwrap();
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[1].tab_id, 2);
        assert_eq!(outcomes[1].epoch, expected_epoch);
        assert!(matches!(outcomes[1].result, SaveResult::DiskMissing));
        assert!(!target_path.exists());
    }
}
