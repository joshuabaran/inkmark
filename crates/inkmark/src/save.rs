//! Background save worker and per-window save queue.
//!
//! Saves run sequentially on a single lazily-spawned worker thread so
//! overlapping writes never race on the same path and the UI thread only pays
//! for an O(1) rope snapshot plus channel handoff.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};

use eframe::egui;
use inkmark_buffer::{SaveReceipt, SaveSnapshot, SaveToken};

use crate::same_file;

pub(crate) struct SaveRequest {
    pub(crate) tab_id: u64,
    pub(crate) doc_gen: u64,
    pub(crate) save_as: bool,
    pub(crate) snapshot: SaveSnapshot,
}

pub(crate) struct SaveOutcome {
    pub(crate) tab_id: u64,
    pub(crate) doc_gen: u64,
    pub(crate) save_as: bool,
    pub(crate) path: PathBuf,
    pub(crate) token: SaveToken,
    pub(crate) result: io::Result<SaveReceipt>,
}

struct InFlight {
    tab_id: u64,
    doc_gen: u64,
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

pub(crate) struct SaveQueue {
    ctx: egui::Context,
    worker: Option<Worker>,
    in_flight: Option<InFlight>,
    queued: VecDeque<SaveRequest>,
    ready: VecDeque<SaveOutcome>,
    #[cfg(test)]
    writer: Option<WriteFn>,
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

    pub(crate) fn enqueue(&mut self, req: SaveRequest) {
        if self.in_flight.is_none() {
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
                last.save_as |= req.save_as;
                return;
            }
        } else if let Some(active) = &self.in_flight
            && active.tab_id == req.tab_id
            && active.doc_gen == req.doc_gen
            && active.token == req.snapshot.token()
            && same_file(&active.path, req.snapshot.path())
        {
            return;
        }
        self.queued.push_back(req);
    }

    pub(crate) fn poll(&mut self) -> Vec<SaveOutcome> {
        let mut out: Vec<SaveOutcome> = self.ready.drain(..).collect();
        while let Some(worker) = &self.worker {
            match worker.outcomes.try_recv() {
                Ok(outcome) => {
                    self.handle_completed(&outcome);
                    out.push(outcome);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    if let Some(meta) = self.in_flight.take() {
                        out.push(disconnected_outcome(meta));
                    }
                    self.dispatch_next();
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
                Ok(outcome) => {
                    self.handle_completed(&outcome);
                    out.push(outcome);
                    out.extend(self.ready.drain(..));
                }
                Err(_) => {
                    self.worker = None;
                    if let Some(meta) = self.in_flight.take() {
                        out.push(disconnected_outcome(meta));
                    }
                    self.dispatch_next();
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

    pub(crate) fn is_saving_path(&self, tab_id: u64, path: &Path) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|m| m.tab_id == tab_id && same_file(&m.path, path))
            || self
                .queued
                .iter()
                .any(|q| q.tab_id == tab_id && same_file(q.snapshot.path(), path))
            || self
                .ready
                .iter()
                .any(|r| r.tab_id == tab_id && same_file(&r.path, path))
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

    pub(crate) fn pending_path(&self, tab_id: u64) -> Option<&Path> {
        self.latest_pending_for(tab_id).map(|(_, path, _)| path)
    }

    pub(crate) fn covers(&self, tab_id: u64, doc_gen: u64, token: SaveToken) -> bool {
        self.latest_pending_for(tab_id)
            .is_some_and(|(gen_id, _, tok)| gen_id == doc_gen && tok == token)
    }

    fn handle_completed(&mut self, outcome: &SaveOutcome) {
        self.in_flight = None;
        if outcome.result.is_err() {
            // Drop queued retries to the same failing target path, keeping any
            // queued Save As to a different path or another tab.
            self.queued.retain(|q| {
                !(q.tab_id == outcome.tab_id
                    && q.doc_gen == outcome.doc_gen
                    && same_file(q.snapshot.path(), &outcome.path))
            });
        }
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
                    let path = job.snapshot.path().to_path_buf();
                    let token = job.snapshot.token();
                    #[cfg(test)]
                    let result = match custom_writer.as_mut() {
                        Some(w) => w(job.snapshot),
                        None => job.snapshot.write(),
                    };
                    #[cfg(not(test))]
                    let result = job.snapshot.write();
                    let outcome = SaveOutcome {
                        tab_id: job.tab_id,
                        doc_gen: job.doc_gen,
                        save_as: job.save_as,
                        path,
                        token,
                        result,
                    };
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
        let path = req.snapshot.path().to_path_buf();
        let token = req.snapshot.token();
        #[cfg(test)]
        let result = match self.writer.as_mut() {
            Some(w) => w(req.snapshot),
            None => req.snapshot.write(),
        };
        #[cfg(not(test))]
        let result = req.snapshot.write();
        self.ready.push_back(SaveOutcome {
            tab_id: req.tab_id,
            doc_gen: req.doc_gen,
            save_as: req.save_as,
            path,
            token,
            result,
        });
        self.ctx.request_repaint();
    }
}

fn disconnected_outcome(meta: InFlight) -> SaveOutcome {
    SaveOutcome {
        tab_id: meta.tab_id,
        doc_gen: meta.doc_gen,
        save_as: meta.save_as,
        path: meta.path,
        token: meta.token,
        result: Err(io::Error::other("save worker exited unexpectedly")),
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
            save_as: false,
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
            save_as: false,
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
            save_as: false,
            snapshot: snap3,
        });
        assert!(queue.covers(1, 0, tok3));

        // Release gate and flush: only #1 and #3 should have written.
        gate_tx.send(()).unwrap();
        let outcomes = queue.flush();
        assert_eq!(outcomes.len(), 2);
        for outcome in outcomes {
            doc.commit_save(outcome.result.unwrap());
        }
        assert!(!queue.has_pending());
        assert!(!doc.is_dirty());
        assert_eq!(*writes.lock().unwrap(), vec!["v0-1", "v0-1-2-3"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v0-1-2-3");
    }
}
