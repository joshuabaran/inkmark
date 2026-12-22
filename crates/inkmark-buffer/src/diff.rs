//! Line-level diffing against a document baseline, and the background worker
//! that keeps change marks current without blocking the UI thread.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use ropey::{Rope, RopeSlice};

use crate::document::Document;
use crate::edit::Change;

/// Quiet time after the last edit before a background diff starts.
pub const DIFF_DEBOUNCE: Duration = Duration::from_millis(24);

/// Maximum inner-loop steps allowed across one Myers divide-and-conquer diff
/// before degrading the remaining unaligned slice to a single replacement hunk.
const MAX_WORK_STEPS: usize = 4_000_000;

/// Kind of line-level change painted as a vertical bar in the gutter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Added,
    Modified,
}

/// Change markers attached to a single line (or summarized over a block).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineMark {
    pub kind: Option<LineKind>,
    pub deleted_above: bool,
    pub deleted_below: bool,
}

impl LineMark {
    pub fn is_empty(self) -> bool {
        self.kind.is_none() && !self.deleted_above && !self.deleted_below
    }
}

/// A single marked line in [`LineChanges`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkedLine {
    pub line: usize,
    pub mark: LineMark,
}

/// Sparse, strictly-ascending set of non-empty [`LineMark`]s for a document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineChanges {
    marks: Vec<MarkedLine>,
}

impl LineChanges {
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn as_slice(&self) -> &[MarkedLine] {
        &self.marks
    }

    pub fn mark(&self, line: usize) -> LineMark {
        self.marks
            .binary_search_by_key(&line, |m| m.line)
            .map_or(LineMark::default(), |i| self.marks[i].mark)
    }

    /// Summarizes all marks within an inclusive line range (e.g. a live leaf
    /// block or a folded heading section).
    pub fn summarize_range(&self, lines: RangeInclusive<usize>) -> LineMark {
        let (&start, &end) = (lines.start(), lines.end());
        if start > end || self.marks.is_empty() {
            return LineMark::default();
        }
        let lo = self.marks.partition_point(|m| m.line < start);
        let hi = self.marks.partition_point(|m| m.line <= end);
        let slice = &self.marks[lo..hi];
        if slice.is_empty() {
            return LineMark::default();
        }
        let deleted_above = slice
            .first()
            .is_some_and(|m| m.line == start && m.mark.deleted_above);
        let deleted_below = slice
            .last()
            .is_some_and(|m| m.line == end && m.mark.deleted_below);
        let all_added = slice.len() - 1 == end - start
            && slice.iter().all(|m| m.mark.kind == Some(LineKind::Added));
        let kind = if all_added {
            Some(LineKind::Added)
        } else {
            let modified = slice.iter().any(|m| {
                m.mark.kind.is_some()
                    || (m.line < end && m.mark.deleted_below)
                    || (m.line > start && m.mark.deleted_above)
            });
            modified.then_some(LineKind::Modified)
        };
        LineMark {
            kind,
            deleted_above,
            deleted_below,
        }
    }

    /// Shifts line indices through `changes` so marks stay aligned while edits
    /// debounce before the next full diff arrives.
    pub fn rebase(&mut self, changes: &[Change]) {
        for change in changes {
            let lc = change.lines;
            let end_old = lc.start.saturating_add(lc.removed);
            self.marks.retain_mut(|m| {
                if m.line <= lc.start {
                    true
                } else if m.line > end_old {
                    m.line = (m.line - lc.removed).saturating_add(lc.inserted);
                    true
                } else {
                    false
                }
            });
        }
    }

    /// Drops any mark whose line index is at or past `line_count`.
    pub fn retain_below(&mut self, line_count: usize) {
        let keep = self.marks.partition_point(|m| m.line < line_count);
        self.marks.truncate(keep);
    }
}

/// Computes line-level change marks turning `baseline` into `current`.
pub fn diff_ropes(baseline: &Rope, current: &Rope) -> LineChanges {
    let old_total = logical_line_count(baseline);
    let new_total = logical_line_count(current);

    if old_total == 0 && new_total == 0 {
        return LineChanges::default();
    }

    // Trim matching prefix without allocating.
    let mut prefix = 0;
    let min_len = old_total.min(new_total);
    while prefix < min_len && logical_line(baseline, prefix) == logical_line(current, prefix) {
        prefix += 1;
    }

    if prefix == old_total && prefix == new_total {
        return LineChanges::default();
    }

    // Trim matching suffix without allocating.
    let mut suffix = 0;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix
        && logical_line(baseline, old_total - 1 - suffix)
            == logical_line(current, new_total - 1 - suffix)
    {
        suffix += 1;
    }

    let old_mid_end = old_total - suffix;
    let new_mid_end = new_total - suffix;
    let old_mid_len = old_mid_end - prefix;
    let new_mid_len = new_mid_end - prefix;

    if old_mid_len == 0 && new_mid_len == 0 {
        return LineChanges::default();
    }

    if old_mid_len == 0 || new_mid_len == 0 {
        let hunk = Hunk {
            old_start: prefix,
            old_end: old_mid_end,
            new_start: prefix,
            new_end: new_mid_end,
        };
        return hunks_to_changes(&[hunk]);
    }

    // Intern the trimmed middle slices into dense u32 IDs with exact equality.
    fn intern_line<'a>(
        interner: &mut HashMap<Cow<'a, str>, u32>,
        next_id: &mut u32,
        slice: RopeSlice<'a>,
    ) -> u32 {
        let key: Cow<'a, str> = match slice.as_str() {
            Some(s) => Cow::Borrowed(s),
            None => Cow::Owned(String::from(slice)),
        };
        if let Some(&id) = interner.get(&key) {
            id
        } else {
            let id = *next_id;
            *next_id += 1;
            interner.insert(key, id);
            id
        }
    }

    let mut interner: HashMap<Cow<'_, str>, u32> =
        HashMap::with_capacity((old_mid_len + new_mid_len).min(65_536));
    let mut next_id = 0u32;

    let mut old_ids = Vec::with_capacity(old_mid_len);
    for i in prefix..old_mid_end {
        old_ids.push(intern_line(
            &mut interner,
            &mut next_id,
            logical_line(baseline, i),
        ));
    }
    let mut new_ids = Vec::with_capacity(new_mid_len);
    for i in prefix..new_mid_end {
        new_ids.push(intern_line(
            &mut interner,
            &mut next_id,
            logical_line(current, i),
        ));
    }
    drop(interner);

    let mut hunks = Vec::new();
    let mut scratch = MyersScratch::new(MAX_WORK_STEPS);
    myers_diff(&old_ids, &new_ids, prefix, prefix, &mut scratch, &mut hunks);

    hunks_to_changes(&hunks)
}

/// Convenience wrapper around [`diff_ropes`] for string slices.
pub fn diff_str(baseline: &str, current: &str) -> LineChanges {
    diff_ropes(&Rope::from_str(baseline), &Rope::from_str(current))
}

/// Logical line count matching [`str::lines`] on LF-normalized ropes.
fn logical_line_count(rope: &Rope) -> usize {
    let bytes = rope.len_bytes();
    if bytes == 0 {
        0
    } else if rope.byte(bytes - 1) == b'\n' {
        rope.len_lines() - 1
    } else {
        rope.len_lines()
    }
}

/// Line `index` with a trailing `\n` stripped, if present.
fn logical_line(rope: &Rope, index: usize) -> RopeSlice<'_> {
    let line = rope.line(index);
    let len = line.len_bytes();
    if len > 0 && line.byte(len - 1) == b'\n' {
        line.byte_slice(..len - 1)
    } else {
        line
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hunk {
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
}

fn push_hunk(hunks: &mut Vec<Hunk>, hunk: Hunk) {
    if hunk.old_start == hunk.old_end && hunk.new_start == hunk.new_end {
        return;
    }
    if let Some(last) = hunks.last_mut()
        && last.old_end == hunk.old_start
        && last.new_end == hunk.new_start
    {
        last.old_end = hunk.old_end;
        last.new_end = hunk.new_end;
    } else {
        hunks.push(hunk);
    }
}

struct MyersScratch {
    vf: Vec<isize>,
    vb: Vec<isize>,
    budget: usize,
}

impl MyersScratch {
    fn new(budget: usize) -> Self {
        Self {
            vf: Vec::new(),
            vb: Vec::new(),
            budget,
        }
    }

    fn ensure_len(&mut self, max_d: usize) {
        let needed = 2 * max_d + 1;
        if self.vf.len() < needed {
            self.vf.resize(needed, -1);
            self.vb.resize(needed, 0);
        }
    }
}

/// Linear-space Myers divide-and-conquer (Myers 1986 §4b).
fn myers_diff(
    a: &[u32],
    b: &[u32],
    old_offset: usize,
    new_offset: usize,
    scratch: &mut MyersScratch,
    hunks: &mut Vec<Hunk>,
) {
    let mut a0 = 0;
    let mut a1 = a.len();
    let mut b0 = 0;
    let mut b1 = b.len();

    while a0 < a1 && b0 < b1 && a[a0] == b[b0] {
        a0 += 1;
        b0 += 1;
    }
    while a0 < a1 && b0 < b1 && a[a1 - 1] == b[b1 - 1] {
        a1 -= 1;
        b1 -= 1;
    }

    let sub_a = &a[a0..a1];
    let sub_b = &b[b0..b1];
    let base_old = old_offset + a0;
    let base_new = new_offset + b0;

    if sub_a.is_empty() && sub_b.is_empty() {
        return;
    }
    if sub_a.is_empty() || sub_b.is_empty() {
        push_hunk(
            hunks,
            Hunk {
                old_start: base_old,
                old_end: base_old + sub_a.len(),
                new_start: base_new,
                new_end: base_new + sub_b.len(),
            },
        );
        return;
    }

    let Some((x, y, u, v)) = find_middle_snake(sub_a, sub_b, scratch) else {
        push_hunk(
            hunks,
            Hunk {
                old_start: base_old,
                old_end: base_old + sub_a.len(),
                new_start: base_new,
                new_end: base_new + sub_b.len(),
            },
        );
        return;
    };

    if (x == 0 && y == 0 && u == 0 && v == 0)
        || (x == sub_a.len() && y == sub_b.len() && u == sub_a.len() && v == sub_b.len())
    {
        push_hunk(
            hunks,
            Hunk {
                old_start: base_old,
                old_end: base_old + sub_a.len(),
                new_start: base_new,
                new_end: base_new + sub_b.len(),
            },
        );
        return;
    }

    myers_diff(&sub_a[..x], &sub_b[..y], base_old, base_new, scratch, hunks);
    myers_diff(
        &sub_a[u..],
        &sub_b[v..],
        base_old + u,
        base_new + v,
        scratch,
        hunks,
    );
}

/// Finds a middle matching snake `(x, y) -> (u, v)` in `a` and `b`, where
/// `a[0] != b[0]` and `a[n-1] != b[m-1]`. Returns `None` if the work budget is
/// exhausted before an overlap is found.
fn find_middle_snake(
    a: &[u32],
    b: &[u32],
    scratch: &mut MyersScratch,
) -> Option<(usize, usize, usize, usize)> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let delta = n - m;
    let odd = (delta & 1) != 0;
    let max_d = ((a.len() + b.len()).div_ceil(2)) as isize;

    // Cap the upfront vector size to what the remaining work budget can reach.
    // At step d, both passes together take 2*(d+1) steps, so sum_{1..=D} ~ D^2.
    let budget_d = ((scratch.budget as f64).sqrt() as usize).saturating_add(2);
    let d_limit = (max_d as usize).min(budget_d) as isize;
    if d_limit == 0 {
        return None;
    }

    let offset = d_limit;
    scratch.ensure_len(d_limit as usize);
    let idx = |k: isize| (k + offset) as usize;

    // Because common prefix and suffix were trimmed, d = 0 cannot advance.
    scratch.vf[idx(0)] = 0;
    scratch.vb[idx(0)] = n;

    let inv_b = n + 1;

    for d in 1..=d_limit {
        let step_cost = 2 * (d as usize + 1);
        if scratch.budget < step_cost {
            scratch.budget = 0;
            return None;
        }
        scratch.budget -= step_cost;

        // Forward pass on diagonals k = x - y in -d..=d (step 2).
        let mut k = -d;
        while k <= d {
            let from_left = if k > -d {
                let prev = scratch.vf[idx(k - 1)];
                (prev >= 0 && prev < n).then_some(prev + 1)
            } else {
                None
            };
            let from_up = if k < d {
                let prev = scratch.vf[idx(k + 1)];
                (prev >= 0 && prev - k <= m).then_some(prev)
            } else {
                None
            };
            let chosen = match (from_left, from_up) {
                (Some(l), Some(u)) => Some(l.max(u)),
                (Some(l), None) => Some(l),
                (None, Some(u)) => Some(u),
                (None, None) => None,
            };
            let Some(mut x) = chosen else {
                scratch.vf[idx(k)] = -1;
                k += 2;
                continue;
            };
            let mut y = x - k;
            let x_start = x;
            let y_start = y;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            scratch.vf[idx(k)] = x;

            if odd {
                let c = k - delta;
                if c > -d && c < d {
                    let rev_x = scratch.vb[idx(c)];
                    if rev_x <= n && x >= rev_x {
                        return Some((x_start as usize, y_start as usize, x as usize, y as usize));
                    }
                }
            }
            k += 2;
        }

        // Reverse pass on diagonals c = (x - y) - delta in -d..=d (step 2).
        let mut c = -d;
        while c <= d {
            let k = c + delta;
            let from_right = if c < d {
                let prev = scratch.vb[idx(c + 1)];
                (prev <= n && prev > 0).then_some(prev - 1)
            } else {
                None
            };
            let from_down = if c > -d {
                let prev = scratch.vb[idx(c - 1)];
                (prev <= n && prev - k >= 0).then_some(prev)
            } else {
                None
            };
            let chosen = match (from_right, from_down) {
                (Some(r), Some(dn)) => Some(r.min(dn)),
                (Some(r), None) => Some(r),
                (None, Some(dn)) => Some(dn),
                (None, None) => None,
            };
            let Some(mut x) = chosen else {
                scratch.vb[idx(c)] = inv_b;
                c += 2;
                continue;
            };
            let mut y = x - k;
            let x_end = x;
            let y_end = y;
            while x > 0 && y > 0 && a[(x - 1) as usize] == b[(y - 1) as usize] {
                x -= 1;
                y -= 1;
            }
            scratch.vb[idx(c)] = x;

            if !odd && k >= -d && k <= d {
                let fwd_x = scratch.vf[idx(k)];
                if fwd_x >= 0 && fwd_x >= x {
                    return Some((x as usize, y as usize, x_end as usize, y_end as usize));
                }
            }
            c += 2;
        }
    }

    None
}

fn hunks_to_changes(hunks: &[Hunk]) -> LineChanges {
    fn set_mark(marks: &mut Vec<MarkedLine>, line: usize, f: impl FnOnce(&mut LineMark)) {
        if let Some(last) = marks.last_mut()
            && last.line == line
        {
            f(&mut last.mark);
            return;
        }
        debug_assert!(marks.last().is_none_or(|m| m.line < line));
        let mut mark = LineMark::default();
        f(&mut mark);
        if !mark.is_empty() {
            marks.push(MarkedLine { line, mark });
        }
    }

    let mut marks: Vec<MarkedLine> = Vec::new();
    for hunk in hunks {
        let old_len = hunk.old_end - hunk.old_start;
        let new_len = hunk.new_end - hunk.new_start;
        match (old_len, new_len) {
            (0, 0) => {}
            (0, _) => {
                for line in hunk.new_start..hunk.new_end {
                    set_mark(&mut marks, line, |m| m.kind = Some(LineKind::Added));
                }
            }
            (_, 0) => {
                if hunk.new_start == 0 {
                    set_mark(&mut marks, 0, |m| m.deleted_above = true);
                } else {
                    set_mark(&mut marks, hunk.new_start - 1, |m| {
                        m.deleted_below = true;
                    });
                }
            }
            (_, _) => {
                let mod_len = old_len.min(new_len);
                for line in hunk.new_start..hunk.new_start + mod_len {
                    set_mark(&mut marks, line, |m| m.kind = Some(LineKind::Modified));
                }
                if new_len > old_len {
                    for line in hunk.new_start + mod_len..hunk.new_end {
                        set_mark(&mut marks, line, |m| m.kind = Some(LineKind::Added));
                    }
                } else if old_len > new_len {
                    set_mark(&mut marks, hunk.new_start + mod_len - 1, |m| {
                        m.deleted_below = true;
                    });
                }
            }
        }
    }

    LineChanges { marks }
}

struct DiffJob {
    generation: u64,
    epoch: u64,
    baseline: Rope,
    current: Rope,
}

struct DiffResult {
    generation: u64,
    epoch: u64,
    changes: LineChanges,
}

struct DiffWorker {
    jobs: Sender<DiffJob>,
    results: Receiver<DiffResult>,
}

/// Keeps a document's gutter change marks current against its baseline text.
///
/// The background worker thread is spawned lazily on the first actual diff so
/// clean, unmodified tabs spawn no threads and do no work on the first frame.
pub struct DiffState {
    baseline: Rope,
    changes: LineChanges,
    /// Document epoch that `changes` reflects (via diff or rebase).
    epoch: u64,
    /// Document epoch of the latest completed diff folded into `changes`.
    settled_epoch: Option<u64>,
    /// Document epoch currently queued or running on the worker.
    requested_epoch: Option<u64>,
    /// When the last edit was observed; `None` means diff immediately without
    /// waiting for [`DIFF_DEBOUNCE`].
    last_change: Option<Instant>,
    generation: Arc<AtomicU64>,
    awake: Arc<AtomicBool>,
    on_result: Arc<dyn Fn() + Send + Sync>,
    worker: Option<DiffWorker>,
}

impl DiffState {
    /// Creates settled change tracking whose baseline is `doc`'s current text.
    /// Does not spawn a worker thread.
    pub fn new(doc: &Document, on_result: impl Fn() + Send + Sync + 'static) -> Self {
        let epoch = doc.epoch();
        Self {
            baseline: doc.rope().clone(),
            changes: LineChanges::default(),
            epoch,
            settled_epoch: Some(epoch),
            requested_epoch: None,
            last_change: None,
            generation: Arc::new(AtomicU64::new(0)),
            awake: Arc::new(AtomicBool::new(true)),
            on_result: Arc::new(on_result),
            worker: None,
        }
    }

    /// Creates unsettled change tracking comparing `doc` against an explicit
    /// `baseline` (e.g. an empty rope for a recovered untitled draft).
    pub fn with_baseline(
        baseline: Rope,
        doc: &Document,
        on_result: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            baseline,
            changes: LineChanges::default(),
            epoch: doc.epoch(),
            settled_epoch: None,
            requested_epoch: None,
            last_change: None,
            generation: Arc::new(AtomicU64::new(0)),
            awake: Arc::new(AtomicBool::new(true)),
            on_result: Arc::new(on_result),
            worker: None,
        }
    }

    /// Adopts `doc`'s current text as the new clean baseline (e.g. on open or
    /// save) and clears all marks.
    pub fn reset_baseline(&mut self, doc: &Document) {
        self.baseline = doc.rope().clone();
        self.generation.fetch_add(1, Ordering::Release);
        self.changes = LineChanges::default();
        self.epoch = doc.epoch();
        self.settled_epoch = Some(self.epoch);
        self.requested_epoch = None;
        self.last_change = None;
        self.drain_stale_results();
    }

    /// Notes that `doc` was replaced by a reload while keeping the existing
    /// baseline so external edits remain visible in the gutter.
    pub fn document_reloaded(&mut self, doc: &Document) {
        self.generation.fetch_add(1, Ordering::Release);
        self.epoch = doc.epoch();
        self.settled_epoch = None;
        self.requested_epoch = None;
        self.last_change = None;
        self.changes.retain_below(doc.line_count());
        self.drain_stale_results();
    }

    /// Requests an immediate diff against the existing baseline (0ms debounce),
    /// rebasing existing marks through any unconsumed edits.
    pub fn diff_immediately(&mut self, doc: &Document) {
        self.generation.fetch_add(1, Ordering::Release);
        if doc.epoch() != self.epoch {
            if let Some(changes) = doc.log().changes_since(self.epoch) {
                let changes: Vec<Change> = changes.copied().collect();
                self.changes.rebase(&changes);
            }
            self.changes.retain_below(doc.line_count());
            self.epoch = doc.epoch();
        }
        self.settled_epoch = None;
        self.requested_epoch = None;
        self.last_change = None;
        self.drain_stale_results();
    }

    /// Controls whether this tab is active. Sleeping tabs neither dispatch new
    /// diffs nor invoke `on_result` to wake the UI.
    pub fn set_awake(&mut self, awake: bool) {
        self.awake.store(awake, Ordering::Release);
    }

    pub fn changes(&self) -> &LineChanges {
        &self.changes
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn is_settled(&self) -> bool {
        self.settled_epoch == Some(self.epoch)
    }

    #[cfg(test)]
    fn has_worker(&self) -> bool {
        self.worker.is_some()
    }

    /// Advances change-mark state for one frame. Returns a debounce wait if a
    /// diff should be dispatched once quiet time elapses.
    pub fn update(&mut self, doc: &Document) -> Option<Duration> {
        let now = Instant::now();
        if doc.epoch() != self.epoch {
            if let Some(changes) = doc.log().changes_since(self.epoch) {
                let changes: Vec<Change> = changes.copied().collect();
                self.changes.rebase(&changes);
            }
            self.changes.retain_below(doc.line_count());
            self.epoch = doc.epoch();
            self.last_change = Some(now);
        }

        let current_gen = self.generation.load(Ordering::Acquire);
        if let Some(worker) = &self.worker {
            let mut latest = None;
            while let Ok(res) = worker.results.try_recv() {
                if res.generation == current_gen {
                    latest = Some(res);
                }
            }
            if let Some(res) = latest {
                self.accept(doc, res);
            }
        }

        if self.settled_epoch == Some(self.epoch) || self.requested_epoch == Some(self.epoch) {
            return None;
        }
        if !self.awake.load(Ordering::Acquire) {
            return None;
        }
        if let Some(last) = self.last_change {
            let quiet = now.saturating_duration_since(last);
            if quiet < DIFF_DEBOUNCE {
                return Some(DIFF_DEBOUNCE - quiet);
            }
        }

        let generation = self.generation.load(Ordering::Acquire);
        let baseline = self.baseline.clone();
        let current = doc.rope().clone();
        let epoch = self.epoch;
        let worker = self.ensure_worker();
        let _ = worker.jobs.send(DiffJob {
            generation,
            epoch,
            baseline,
            current,
        });
        self.requested_epoch = Some(epoch);
        None
    }

    fn accept(&mut self, doc: &Document, mut res: DiffResult) {
        if res.epoch > doc.epoch() || self.settled_epoch.is_some_and(|e| e >= res.epoch) {
            return;
        }
        if res.epoch < doc.epoch() {
            let Some(changes) = doc.log().changes_since(res.epoch) else {
                return;
            };
            let changes: Vec<Change> = changes.copied().collect();
            res.changes.rebase(&changes);
            res.changes.retain_below(doc.line_count());
            self.changes = res.changes;
            self.epoch = doc.epoch();
            self.settled_epoch = Some(res.epoch);
            return;
        }
        self.changes = res.changes;
        self.epoch = res.epoch;
        self.settled_epoch = Some(res.epoch);
    }

    fn drain_stale_results(&self) {
        if let Some(worker) = &self.worker {
            while worker.results.try_recv().is_ok() {}
        }
    }

    fn ensure_worker(&mut self) -> &DiffWorker {
        if self.worker.is_none() {
            let (jobs, job_rx) = mpsc::channel::<DiffJob>();
            let (result_tx, results) = mpsc::channel::<DiffResult>();
            let generation = Arc::clone(&self.generation);
            let awake = Arc::clone(&self.awake);
            let on_result = Arc::clone(&self.on_result);
            std::thread::Builder::new()
                .name("inkmark-diff".into())
                .spawn(move || {
                    while let Ok(mut job) = job_rx.recv() {
                        while let Ok(newer) = job_rx.try_recv() {
                            job = newer;
                        }
                        if job.generation != generation.load(Ordering::Acquire) {
                            continue;
                        }
                        let changes = diff_ropes(&job.baseline, &job.current);
                        if job.generation != generation.load(Ordering::Acquire) {
                            continue;
                        }
                        let res = DiffResult {
                            generation: job.generation,
                            epoch: job.epoch,
                            changes,
                        };
                        if result_tx.send(res).is_err() {
                            break;
                        }
                        if awake.load(Ordering::Acquire) {
                            on_result();
                        }
                    }
                })
                .expect("spawn diff thread");
            self.worker = Some(DiffWorker { jobs, results });
        }
        self.worker.as_ref().expect("worker just initialized")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use crate::{Edit, EditKind, Selection};

    use super::*;

    fn added() -> LineMark {
        LineMark {
            kind: Some(LineKind::Added),
            deleted_above: false,
            deleted_below: false,
        }
    }

    fn modified() -> LineMark {
        LineMark {
            kind: Some(LineKind::Modified),
            deleted_above: false,
            deleted_below: false,
        }
    }

    fn wait_settled(state: &mut DiffState, doc: &Document) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.is_settled() {
            assert!(Instant::now() < deadline, "diff never settled");
            if let Some(wait) = state.update(doc) {
                std::thread::sleep(wait.min(Duration::from_millis(5)));
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn empty_and_identical_documents_produce_no_marks() {
        assert!(diff_str("", "").is_empty());
        assert!(diff_str("a\nb\n", "a\nb\n").is_empty());
        assert!(diff_str("a\nb", "a\nb\n").is_empty());
        assert!(diff_str("a\nb\n", "a\nb").is_empty());
    }

    #[test]
    fn empty_to_text_marks_all_lines_added() {
        let c = diff_str("", "one\ntwo\nthree\n");
        assert_eq!(c.len(), 3);
        assert_eq!(c.mark(0), added());
        assert_eq!(c.mark(1), added());
        assert_eq!(c.mark(2), added());
        assert!(c.mark(3).is_empty());
    }

    #[test]
    fn text_to_empty_marks_deleted_above_line_zero() {
        let c = diff_str("one\ntwo\n", "");
        assert_eq!(
            c.as_slice(),
            &[MarkedLine {
                line: 0,
                mark: LineMark {
                    kind: None,
                    deleted_above: true,
                    deleted_below: false,
                },
            }]
        );
    }

    #[test]
    fn pure_add_at_top_middle_and_bottom() {
        let top = diff_str("a\nb\n", "x\na\nb\n");
        assert_eq!(
            top.as_slice(),
            &[MarkedLine {
                line: 0,
                mark: added()
            }]
        );

        let mid = diff_str("a\nb\n", "a\nx\ny\nb\n");
        assert_eq!(
            mid.as_slice(),
            &[
                MarkedLine {
                    line: 1,
                    mark: added()
                },
                MarkedLine {
                    line: 2,
                    mark: added()
                },
            ]
        );

        let bot = diff_str("a\nb\n", "a\nb\nx\n");
        assert_eq!(
            bot.as_slice(),
            &[MarkedLine {
                line: 2,
                mark: added()
            }]
        );
    }

    #[test]
    fn pure_delete_at_top_middle_and_bottom() {
        let top = diff_str("x\na\nb\n", "a\nb\n");
        assert_eq!(
            top.as_slice(),
            &[MarkedLine {
                line: 0,
                mark: LineMark {
                    kind: None,
                    deleted_above: true,
                    deleted_below: false,
                },
            }]
        );

        let mid = diff_str("a\nx\ny\nb\n", "a\nb\n");
        assert_eq!(
            mid.as_slice(),
            &[MarkedLine {
                line: 0,
                mark: LineMark {
                    kind: None,
                    deleted_above: false,
                    deleted_below: true,
                },
            }]
        );

        let bot = diff_str("a\nb\nx\n", "a\nb\n");
        assert_eq!(
            bot.as_slice(),
            &[MarkedLine {
                line: 1,
                mark: LineMark {
                    kind: None,
                    deleted_above: false,
                    deleted_below: true,
                },
            }]
        );
    }

    #[test]
    fn delete_above_and_below_same_line() {
        let c = diff_str("del1\nkeep\ndel2\n", "keep\n");
        assert_eq!(
            c.as_slice(),
            &[MarkedLine {
                line: 0,
                mark: LineMark {
                    kind: None,
                    deleted_above: true,
                    deleted_below: true,
                },
            }]
        );
    }

    #[test]
    fn modify_mod_plus_add_and_mod_plus_delete() {
        let m = diff_str("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(
            m.as_slice(),
            &[MarkedLine {
                line: 1,
                mark: modified()
            }]
        );

        let mod_add = diff_str("a\nb\nc\n", "a\nB1\nB2\nB3\nc\n");
        assert_eq!(
            mod_add.as_slice(),
            &[
                MarkedLine {
                    line: 1,
                    mark: modified()
                },
                MarkedLine {
                    line: 2,
                    mark: added()
                },
                MarkedLine {
                    line: 3,
                    mark: added()
                },
            ]
        );

        let mod_del = diff_str("a\nb1\nb2\nb3\nc\n", "a\nB\nc\n");
        assert_eq!(
            mod_del.as_slice(),
            &[MarkedLine {
                line: 1,
                mark: LineMark {
                    kind: Some(LineKind::Modified),
                    deleted_above: false,
                    deleted_below: true,
                },
            }]
        );
    }

    #[test]
    fn summarize_range_handles_all_added_mixed_and_internal_deletions() {
        let all_added = diff_str("a\n", "a\nx\ny\nz\n");
        assert_eq!(all_added.summarize_range(1..=3), added());
        assert_eq!(all_added.summarize_range(0..=3), modified());

        let internal_del = diff_str("a\ndel\nb\n", "a\nb\n");
        assert_eq!(internal_del.summarize_range(0..=1), modified());
        assert_eq!(
            internal_del.summarize_range(0..=0),
            LineMark {
                kind: None,
                deleted_above: false,
                deleted_below: true,
            }
        );

        let boundary_del = diff_str("del_top\na\nb\ndel_bot\n", "a\nb\n");
        assert_eq!(
            boundary_del.summarize_range(0..=1),
            LineMark {
                kind: None,
                deleted_above: true,
                deleted_below: true,
            }
        );
    }

    #[test]
    fn rebase_shifts_marks_across_line_inserts_and_deletes() {
        let mut doc = Document::from_text("l0\nl1\nl2\nl3\nl4\n");
        let mut c = diff_str("l0\nl1\nl2\nl3\nl4\n", "l0\nl1\nL2\nl3\nL4\n");
        assert_eq!(c.mark(2), modified());
        assert_eq!(c.mark(4), modified());

        let before = doc.epoch();
        // Insert two lines after l0.
        doc.apply(
            vec![Edit::insert(3, "x\ny\n")],
            Selection::caret(3),
            Selection::caret(7),
            EditKind::Other,
        )
        .unwrap();
        let changes: Vec<Change> = doc.log().changes_since(before).unwrap().copied().collect();
        c.rebase(&changes);
        assert!(c.mark(2).is_empty());
        assert_eq!(c.mark(4), modified());
        assert_eq!(c.mark(6), modified());

        // Delete lines covering l4 (shifted index 4).
        let before2 = doc.epoch();
        let start = doc.line_to_byte(3);
        let end = doc.line_to_byte(5);
        doc.apply(
            vec![Edit::delete(start..end)],
            Selection::caret(start),
            Selection::caret(start),
            EditKind::Other,
        )
        .unwrap();
        let changes2: Vec<Change> = doc.log().changes_since(before2).unwrap().copied().collect();
        c.rebase(&changes2);
        assert_eq!(
            c.as_slice(),
            &[MarkedLine {
                line: 4,
                mark: modified()
            }]
        );
    }

    #[test]
    fn pathological_large_rewrite_degrades_gracefully_and_finishes_fast() {
        let mut old = String::new();
        let mut new = String::new();
        for i in 0..25_000 {
            old.push_str(&format!("old line {i}\n"));
            new.push_str(&format!("new line {i}\n"));
        }
        let start = Instant::now();
        let c = diff_str(&old, &new);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "pathological diff took {:?}",
            start.elapsed()
        );
        assert_eq!(c.len(), 25_000);
        assert_eq!(c.mark(0), modified());
        assert_eq!(c.mark(24_999), modified());
    }

    #[test]
    fn diff_state_lazy_worker_async_settle_and_sleep_behavior() {
        let mut doc = Document::from_text("one\ntwo\n");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut state = DiffState::new(&doc, move || {
            wakes_cb.fetch_add(1, Ordering::Relaxed);
        });

        // Clean tab spawns no worker thread and performs zero wakes.
        assert!(state.is_settled());
        assert!(!state.has_worker());
        assert_eq!(state.update(&doc), None);
        assert!(!state.has_worker());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);

        // Editing triggers debounced diff and spawns worker lazily.
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, "three\n")],
            Selection::caret(end),
            Selection::caret(end + 6),
            EditKind::Other,
        )
        .unwrap();
        assert!(state.update(&doc).is_some());
        assert!(!state.has_worker());
        wait_settled(&mut state, &doc);
        assert!(state.has_worker());
        assert_eq!(state.changes().mark(2), added());
        let wakes_after_edit = wakes.load(Ordering::Relaxed);
        assert!(wakes_after_edit > 0);

        // Sleeping tab neither dispatches diffs nor wakes UI.
        state.set_awake(false);
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, "four\n")],
            Selection::caret(end),
            Selection::caret(end + 5),
            EditKind::Other,
        )
        .unwrap();
        assert_eq!(state.update(&doc), None);
        std::thread::sleep(DIFF_DEBOUNCE + Duration::from_millis(40));
        assert_eq!(state.update(&doc), None);
        assert!(!state.is_settled());
        assert_eq!(wakes.load(Ordering::Relaxed), wakes_after_edit);

        // Waking resumes and settles.
        state.set_awake(true);
        wait_settled(&mut state, &doc);
        assert_eq!(state.changes().mark(3), added());
        assert!(wakes.load(Ordering::Relaxed) > wakes_after_edit);

        // reset_baseline clears marks and cancels stale work.
        state.reset_baseline(&doc);
        assert!(state.is_settled());
        assert!(state.changes().is_empty());
    }

    #[test]
    fn diff_state_with_baseline_and_document_reloaded_preserve_baseline() {
        let doc = Document::from_text("draft 1\ndraft 2\n");
        let mut state = DiffState::with_baseline(Rope::new(), &doc, || {});
        assert!(!state.is_settled());
        wait_settled(&mut state, &doc);
        assert_eq!(state.changes().mark(0), added());
        assert_eq!(state.changes().mark(1), added());

        // Reloading with new text keeps the empty baseline.
        let reloaded = Document::from_text("draft 1\ndraft 2\ndraft 3\n");
        state.document_reloaded(&reloaded);
        assert!(!state.is_settled());
        wait_settled(&mut state, &reloaded);
        assert_eq!(state.changes().mark(2), added());
    }

    #[test]
    fn diff_state_generation_cancel_and_stale_epoch_rebase() {
        let mut doc = Document::from_text("a\nb\nc\n");
        let mut state = DiffState::new(&doc, || {});

        // Trigger a diff for epoch 1, then immediately reset baseline.
        doc.apply(
            vec![Edit::replace(2..3, "B")],
            Selection::caret(2),
            Selection::caret(3),
            EditKind::Other,
        )
        .unwrap();
        state.update(&doc);
        std::thread::sleep(DIFF_DEBOUNCE + Duration::from_millis(10));
        state.update(&doc);
        state.reset_baseline(&doc);
        std::thread::sleep(Duration::from_millis(30));
        state.update(&doc);
        assert!(state.is_settled());
        assert!(state.changes().is_empty());

        // Edit line 1, let diff settle, then test diff_immediately after an edit.
        doc.apply(
            vec![Edit::replace(4..5, "C")],
            Selection::caret(4),
            Selection::caret(5),
            EditKind::Other,
        )
        .unwrap();
        state.diff_immediately(&doc);
        // 0ms debounce: update dispatches immediately without returning a wait.
        assert_eq!(state.update(&doc), None);
        wait_settled(&mut state, &doc);
        assert_eq!(state.changes().mark(2), modified());
    }
}
