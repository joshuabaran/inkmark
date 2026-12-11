use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use inkmark_buffer::{Bias, Change, Document};

use crate::map::SourceMap;
use crate::{DefinitionLabel, MarkdownParser, ParseOutput, normalize_label};

/// Quiet time after the last edit before a full background parse starts.
pub const DEBOUNCE: Duration = Duration::from_millis(24);
/// How long a tab that is not showing keeps an in-flight parse. A quick
/// switch still uses that result. After this, the result is ignored and
/// the worker goes back to sleep until the tab is shown again.
const PARK_AFTER: Duration = Duration::from_secs(2);
/// Regions larger than this skip the local reparse and wait for the
/// background parse (e.g. edits inside a huge top-level list).
const LOCAL_REPARSE_LIMIT: usize = 64 * 1024;
/// Catching up through more edits than this is left to the background parse.
const MAX_CATCH_UP_EDITS: usize = 64;

impl ParseOutput {
    /// A placeholder for a document not parsed yet.
    pub fn unparsed(len: usize) -> Self {
        Self {
            blocks: Default::default(),
            map: SourceMap::unparsed(len),
            link_defs: Default::default(),
            footnotes: Default::default(),
            definitions: Vec::new(),
        }
    }

    fn rebase(&mut self, change: &Change) {
        self.map.rebase(change);
        self.blocks.rebase(change);
        for d in &mut self.definitions {
            d.range = change.map(d.range.start, Bias::Left)..change.map(d.range.end, Bias::Right);
        }
    }

    /// Brings this output (a parse of `doc` at epoch `since`) up to date:
    /// shifts everything through the edits since, then re-parses the
    /// top-level blocks they touched. Returns `false` if the edit log no
    /// longer reaches back to `since`.
    pub fn catch_up(&mut self, parser: &dyn MarkdownParser, doc: &Document, since: u64) -> bool {
        let Some(changes) = doc.log().changes_since(since) else {
            return false;
        };
        let changes: Vec<Change> = changes.copied().collect();
        for change in &changes {
            self.rebase(change);
        }
        if changes.len() > MAX_CATCH_UP_EDITS {
            return true;
        }
        // Where each edit's new text ended up after the edits that followed.
        let mut dirty: Vec<Range<usize>> = changes
            .iter()
            .enumerate()
            .map(|(i, c)| {
                changes[i + 1..]
                    .iter()
                    .fold(c.start..c.new_end, |r, later| {
                        later.map(r.start, Bias::Left)..later.map(r.end, Bias::Right)
                    })
            })
            .collect();
        dirty.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for r in dirty {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        // Local reparses don't change lengths, so order doesn't matter.
        for r in merged {
            self.reparse_local(parser, doc, r);
        }
        true
    }

    /// Re-parses the top-level blocks around `dirty` (current offsets) in place.
    fn reparse_local(&mut self, parser: &dyn MarkdownParser, doc: &Document, dirty: Range<usize>) {
        let mut region = match self.blocks.top_level_span(dirty.clone(), 1) {
            Some(r) => r.start.min(dirty.start)..r.end.max(dirty.end),
            None => 0..doc.len(),
        };
        // If the edit touches byte 0 and the buffer starts with a YAML
        // frontmatter opener (`---`), extend `region.end` through the new
        // closer (plus one neighbour) so deleting or shortening the old closer
        // matches a full parse when a later `---`/`...` exists.
        if region.start == 0 && doc.slice(0..doc.floor_char_boundary(doc.len().min(3))) == "---" {
            let cap = doc.floor_char_boundary(doc.len().min(LOCAL_REPARSE_LIMIT + 1));
            let head = doc.slice(0..cap);
            if let Some(fm_end) = crate::pulldown::leading_frontmatter_end(&head) {
                region.end = region.end.max(fm_end);
                if let Some(blocks) = self.blocks.top_level_span(0..fm_end, 1) {
                    region.end = region.end.max(blocks.end);
                }
            }
        }
        // Line-align, then widen to whole top-level blocks until stable.
        loop {
            let start = doc.line_to_byte(doc.byte_to_line(region.start));
            let end_line = doc.byte_to_line(region.end);
            let end = if region.end == doc.line_to_byte(end_line) {
                region.end
            } else {
                (doc.line_range(end_line).end + 1).min(doc.len())
            };
            let mut widened = start..end;
            if let Some(blocks) = self.blocks.top_level_span(widened.clone(), 0) {
                widened = widened.start.min(blocks.start)..widened.end.max(blocks.end);
            }
            if widened == region {
                break;
            }
            region = widened;
        }
        if region.is_empty() || region.len() > LOCAL_REPARSE_LIMIT {
            return;
        }
        let changed = self.splice_parsed(parser, doc, region.clone(), true);
        // The region above already has the new styles. References in other
        // blocks still wear the style from the last full parse.
        self.restyle_references(parser, doc, &region, &changed);
    }

    /// Parses `region` with stand-in definitions for labels defined outside
    /// it and splices the spans and blocks back. When `update_defs` is set
    /// (the edited region, not a later restyle), definitions inside `region`
    /// are replaced and labels whose resolved definition changed are returned.
    fn splice_parsed(
        &mut self,
        parser: &dyn MarkdownParser,
        doc: &Document,
        region: Range<usize>,
        update_defs: bool,
    ) -> Vec<DefinitionLabel> {
        // YAML frontmatter is only valid at byte 0 of the document. When
        // reparsing a region that starts later, prepend a newline so a
        // mid-document `---` block cannot be misread as frontmatter.
        let prefix = usize::from(region.start > 0);
        let mut text = String::with_capacity(prefix + region.len());
        if prefix > 0 {
            text.push('\n');
        }
        text.push_str(&doc.slice(region.clone()));
        let len = text.len();
        self.append_standins(&mut text, &region);
        let mut local = parser.parse(&text);
        let offset = region.start;
        let spans = local
            .map
            .iter()
            .filter(|s| s.range.end > prefix && s.range.start < len)
            .map(|mut s| {
                let start = s.range.start.max(prefix) - prefix + offset;
                let end = s.range.end.min(len) - prefix + offset;
                s.range = start..end;
                s
            })
            .collect();
        let blocks = std::mem::take(&mut local.blocks)
            .iter()
            .filter(|b| {
                (b.range.end > prefix && b.range.start < len)
                    || (b.range.is_empty() && b.range.start >= prefix && b.range.start <= len)
            })
            .map(|mut b| {
                let start = b.range.start.max(prefix) - prefix + offset;
                let end = b.range.end.min(len) - prefix + offset;
                b.range = start..end;
                b
            })
            .collect();
        let changed = if update_defs {
            self.replace_definitions(&region, prefix, len, &mut local)
        } else {
            Vec::new()
        };
        self.map.splice(region.clone(), spans);
        self.blocks.splice(region, blocks);
        changed
    }

    /// Definitions that live outside `region`, written after its bytes so a
    /// reference inside it still parses as a link or footnote. Only labels
    /// the region actually mentions are included, and only the earliest
    /// definition of each. A deleted definition collapses to an empty range
    /// and is not revived here. Stand-in spans start at `len` and are
    /// dropped; a placeholder destination is enough, because a reference's
    /// spans don't carry the URL.
    fn append_standins(&self, text: &mut String, region: &Range<usize>) {
        let refs = referenced(text);
        if refs.links.is_empty() && refs.footnotes.is_empty() {
            return;
        }
        let mut emitted = false;
        let mut seen: HashSet<&DefinitionLabel> = HashSet::new();
        for def in &self.definitions {
            if def.range.is_empty() || !strictly_outside(&def.range, region) {
                continue;
            }
            if !seen.insert(&def.label) {
                continue;
            }
            let wanted = match &def.label {
                DefinitionLabel::Link(label) => refs.links.contains(label),
                DefinitionLabel::Footnote(label) => {
                    let folded = normalize_label(label);
                    refs.footnotes.contains(label.as_str()) || refs.footnotes.contains(&folded)
                }
            };
            if !wanted {
                continue;
            }
            let Some(line) = standin_line(&def.label) else {
                continue;
            };
            if !emitted {
                text.push_str("\n\n");
                emitted = true;
            }
            text.push_str(&line);
        }
    }

    /// Re-parses top-level blocks outside `region` that mention a label whose
    /// definition just changed, so their references gain or lose link and
    /// footnote style without waiting for the full parse. A block over the
    /// local-reparse limit waits, as an edit inside it would.
    fn restyle_references(
        &mut self,
        parser: &dyn MarkdownParser,
        doc: &Document,
        region: &Range<usize>,
        changed: &[DefinitionLabel],
    ) {
        if changed.is_empty() {
            return;
        }
        let blocks: Vec<Range<usize>> = self
            .blocks
            .top_level()
            .filter(|b| strictly_outside(&b.range, region))
            .map(|b| b.range)
            .filter(|r| !r.is_empty() && r.len() <= LOCAL_REPARSE_LIMIT)
            .filter(|r| mentions(&doc.slice(r.clone()), changed))
            .collect();
        for range in blocks {
            // The text of these blocks did not change, so their definitions
            // stay as `replace_definitions` just left them.
            let _ = self.splice_parsed(parser, doc, range, false);
        }
    }
}

fn strictly_outside(range: &Range<usize>, region: &Range<usize>) -> bool {
    range.end <= region.start || range.start >= region.end
}

fn standin_line(label: &DefinitionLabel) -> Option<String> {
    let (body, line) = match label {
        DefinitionLabel::Link(label) => (label.as_str(), format!("[{label}]: x\n")),
        DefinitionLabel::Footnote(label) => (label.as_str(), format!("[^{label}]: x\n")),
    };
    // A newline would escape the stand-in and could be read as part of the
    // region above it. Anything else is the label as stored.
    if body.is_empty() || body.contains(['\n', '\r']) {
        None
    } else {
        Some(line)
    }
}

struct Referenced {
    links: HashSet<String>,
    footnotes: HashSet<String>,
}

/// Link and footnote labels `text` mentions in complete `[...]` groups.
/// Link labels are normalized. An unclosed `[` is skipped so a later
/// reference in the same block is still seen.
fn referenced(text: &str) -> Referenced {
    let mut refs = Referenced {
        links: HashSet::new(),
        footnotes: HashSet::new(),
    };
    let mut rest = text;
    while let Some(rel) = rest.find('[') {
        let after = &rest[rel + 1..];
        let (footnote, body) = match after.strip_prefix('^') {
            Some(stripped) => (true, stripped),
            None => (false, after),
        };
        let Some(content) = bracket_body(body) else {
            rest = &rest[rel + 1..];
            continue;
        };
        if footnote {
            refs.footnotes.insert(normalize_label(content));
            refs.footnotes.insert(content.to_string());
        } else if !content.is_empty() {
            refs.links.insert(normalize_label(content));
        }
        let consumed = rel + 1 + (after.len() - body.len()) + content.len() + 1;
        rest = &rest[consumed..];
    }
    refs
}

/// Whether `text` holds a link or footnote reference to one of `changed`.
/// An unclosed `[` reparses the block: missing a real reference leaves the
/// old style up until the full parse.
fn mentions(text: &str, changed: &[DefinitionLabel]) -> bool {
    let mut rest = text;
    while let Some(rel) = rest.find('[') {
        let after = &rest[rel + 1..];
        let (footnote, body) = match after.strip_prefix('^') {
            Some(stripped) => (true, stripped),
            None => (false, after),
        };
        let Some(content) = bracket_body(body) else {
            return true;
        };
        let hit = if footnote {
            changed.iter().any(|label| match label {
                DefinitionLabel::Footnote(name) => {
                    name == content || normalize_label(name) == normalize_label(content)
                }
                DefinitionLabel::Link(_) => false,
            })
        } else {
            let norm = normalize_label(content);
            changed
                .iter()
                .any(|label| matches!(label, DefinitionLabel::Link(name) if name == &norm))
        };
        if hit {
            return true;
        }
        let consumed = rel + 1 + (after.len() - body.len()) + content.len() + 1;
        rest = &rest[consumed..];
    }
    false
}

/// The insides of a `[...]` group, or `None` when a nested `[` or the end of
/// the text makes the group ambiguous.
fn bracket_body(text: &str) -> Option<&str> {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            ']' => return Some(&text[..i]),
            '[' => return None,
            _ => {}
        }
    }
    None
}

impl ParseOutput {
    /// After a local reparse of `region`: the definitions that were in it
    /// are replaced by the ones it has now (from `local`, a parse of its
    /// `len` bytes plus stand-ins after them). A label nothing defines any
    /// more stops resolving, instead of lingering until the full parse.
    /// Labels that start or stop resolving are returned so references
    /// outside `region` can be restyled. A destination change is not among
    /// them: reference spans do not carry the URL, and `link_defs` is
    /// updated here for the click.
    fn replace_definitions(
        &mut self,
        region: &Range<usize>,
        prefix: usize,
        len: usize,
        local: &mut ParseOutput,
    ) -> Vec<DefinitionLabel> {
        let inside = |r: &Range<usize>| region.start <= r.start && r.end <= region.end;
        let mut touched: Vec<DefinitionLabel> = Vec::new();
        self.definitions.retain(|d| {
            let keep = !inside(&d.range);
            if !keep {
                touched.push(d.label.clone());
            }
            keep
        });
        let added = std::mem::take(&mut local.definitions)
            .into_iter()
            .filter(|d| d.range.end > prefix && d.range.start < len)
            .map(|mut d| {
                let start = d.range.start.max(prefix) - prefix + region.start;
                let end = d.range.end.min(len) - prefix + region.start;
                d.range = start..end;
                d
            });
        for d in added {
            touched.push(d.label.clone());
            self.definitions.push(d);
        }
        self.definitions.sort_by_key(|d| d.range.start);
        // Each label touched resolves to its earliest remaining definition,
        // wherever that is, or not at all. Only a label that starts or stops
        // resolving is returned. Typing a new destination, or widening over
        // a definition that is still there, must not reparse every reference.
        let mut seen: HashSet<&DefinitionLabel> = HashSet::new();
        let mut changed: Vec<DefinitionLabel> = Vec::new();
        for label in &touched {
            if !seen.insert(label) {
                continue;
            }
            let previous = self.resolved(label).is_some();
            self.retarget(label);
            if self.resolved(label).is_some() != previous {
                changed.push(label.clone());
            }
        }
        changed
    }

    /// The destination a label resolves to, or `None` when it doesn't.
    /// Footnotes have no destination; presence is an empty string.
    fn resolved(&self, label: &DefinitionLabel) -> Option<String> {
        match label {
            DefinitionLabel::Link(label) => self.link_defs.get(label).cloned(),
            DefinitionLabel::Footnote(label) => {
                self.footnotes.contains(label).then_some(String::new())
            }
        }
    }

    fn retarget(&mut self, label: &DefinitionLabel) {
        let dest = self
            .definitions
            .iter()
            .find(|d| !d.range.is_empty() && &d.label == label)
            .map(|d| d.dest.clone());
        match label {
            DefinitionLabel::Link(label) => match dest {
                Some(dest) => {
                    self.link_defs.insert(label.clone(), dest);
                }
                None => {
                    self.link_defs.remove(label);
                }
            },
            DefinitionLabel::Footnote(label) => {
                if dest.is_some() {
                    self.footnotes.insert(label.clone());
                } else {
                    self.footnotes.remove(label);
                }
            }
        }
    }
}

struct Job {
    generation: u64,
    epoch: u64,
    text: String,
}

/// Keeps a document's parse current: a local reparse on every edit for
/// immediate feedback, and a debounced full parse on a worker thread that
/// replaces it once it arrives.
pub struct ParseState {
    parser: Arc<dyn MarkdownParser>,
    output: ParseOutput,
    /// Document epoch `output` reflects.
    epoch: u64,
    /// Epoch of the last full parse folded into `output`.
    full_epoch: Option<u64>,
    requested: Option<u64>,
    last_change: Instant,
    /// Bumped by `reset` and by parking. Jobs carry the value from when
    /// they were sent. The worker reads this and drops a job that no
    /// longer matches, instead of parsing it or sending the output back.
    generation: Arc<AtomicU64>,
    /// Bumped whenever `output` changes. Callers cache on this.
    revision: u64,
    jobs: Sender<Job>,
    results: Receiver<(u64, u64, ParseOutput)>,
    /// When false, a finished parse does not wake the UI. The result stays
    /// in the channel until [`update`](Self::update).
    awake: Arc<AtomicBool>,
    /// When the tab last went to sleep. `None` while it is awake, or once
    /// the in-flight job has been parked.
    slept_at: Option<Instant>,
    /// A parked tab does not send another job until it is awake.
    parked: bool,
    /// [`park_if_idle`](Self::park_if_idle) waits this long. Tests shorten it.
    park_after: Duration,
}

impl ParseState {
    /// Starts the worker. `on_result` runs on the worker thread whenever a
    /// parse finishes, e.g. to wake the UI.
    pub fn new(
        parser: Arc<dyn MarkdownParser>,
        doc: &Document,
        on_result: impl Fn() + Send + 'static,
    ) -> Self {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (result_tx, results) = mpsc::channel();
        let worker_parser = Arc::clone(&parser);
        let awake = Arc::new(AtomicBool::new(true));
        let worker_awake = Arc::clone(&awake);
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = Arc::clone(&generation);
        std::thread::Builder::new()
            .name("inkmark-parse".into())
            .spawn(move || {
                while let Ok(mut job) = job_rx.recv() {
                    // Only the newest text matters.
                    while let Ok(newer) = job_rx.try_recv() {
                        job = newer;
                    }
                    // Parked or reset while this job waited in the queue.
                    if job.generation != worker_generation.load(Ordering::Acquire) {
                        continue;
                    }
                    let output = worker_parser.parse(&job.text);
                    // Parked or reset while this parse was running. Drop the
                    // output here so it is not retained until the tab returns.
                    if job.generation != worker_generation.load(Ordering::Acquire) {
                        continue;
                    }
                    if result_tx.send((job.generation, job.epoch, output)).is_err() {
                        break;
                    }
                    // A tab that is not showing must not wake the window.
                    // The result waits until that tab is parsed again.
                    if worker_awake.load(Ordering::Acquire) {
                        on_result();
                    }
                }
            })
            .expect("spawn parse thread");
        let mut state = Self {
            parser,
            output: ParseOutput::default(),
            epoch: 0,
            full_epoch: None,
            requested: None,
            last_change: Instant::now(),
            generation,
            revision: 0,
            jobs,
            results,
            awake,
            slept_at: None,
            parked: false,
            park_after: PARK_AFTER,
        };
        state.reset(doc);
        state
    }

    /// Starts over for a newly loaded document.
    pub fn reset(&mut self, doc: &Document) {
        self.output = ParseOutput::unparsed(doc.len());
        self.epoch = doc.epoch();
        self.full_epoch = None;
        self.requested = None;
        // No debounce for the first parse.
        self.last_change = Instant::now() - DEBOUNCE;
        // Results for the previous document, queued or still being
        // computed, carry the old generation and are ignored. The worker
        // sees this too and does not start the next queued job.
        self.generation.fetch_add(1, Ordering::Release);
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn output(&self) -> &ParseOutput {
        &self.output
    }

    /// Changes whenever [`output`](Self::output) does: a local reparse, a
    /// full parse landing, or [`reset`](Self::reset).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether `output` comes from a full parse of the current text (as
    /// opposed to local reparses that may miss non-local effects).
    pub fn is_settled(&self) -> bool {
        self.full_epoch == Some(self.epoch)
    }

    /// `false` for a tab that is not showing. Its worker still finishes the
    /// job it already has, and does not ask for a frame when that job ends.
    pub fn set_awake(&mut self, awake: bool) {
        let was = self.awake.swap(awake, Ordering::Release);
        if awake {
            self.slept_at = None;
            self.parked = false;
        } else if was {
            self.slept_at = Some(Instant::now());
        }
    }

    /// After two seconds asleep, cancel the in-flight job. The worker sees
    /// the new generation and does not parse a queued follow-up or send the
    /// output back. Results that already arrived are dropped here, including
    /// on later frames while the tab stays parked. The next
    /// [`update`](Self::update) while awake starts a fresh parse.
    pub fn park_if_idle(&mut self) {
        if self.awake.load(Ordering::Acquire) {
            return;
        }
        if !self.parked {
            let Some(at) = self.slept_at else {
                return;
            };
            if at.elapsed() < self.park_after {
                return;
            }
            self.generation.fetch_add(1, Ordering::Release);
            self.requested = None;
            self.parked = true;
            self.slept_at = None;
        }
        while self.results.try_recv().is_ok() {}
    }

    /// Call every frame. Returns how long until it wants to run again (a
    /// pending debounce), if anything is pending.
    pub fn update(&mut self, doc: &Document) -> Option<Duration> {
        let now = Instant::now();
        while let Ok((generation, epoch, output)) = self.results.try_recv() {
            if generation == self.generation.load(Ordering::Acquire) {
                self.accept(doc, epoch, output);
            }
        }
        if doc.epoch() != self.epoch {
            if !self.output.catch_up(self.parser.as_ref(), doc, self.epoch) {
                self.output = ParseOutput::unparsed(doc.len());
            }
            self.epoch = doc.epoch();
            self.revision = self.revision.wrapping_add(1);
            self.last_change = now;
        }
        // Asleep and parked: do not copy the document onto the worker.
        if self.parked && !self.awake.load(Ordering::Acquire) {
            return None;
        }
        if self.full_epoch == Some(self.epoch) || self.requested == Some(self.epoch) {
            return None;
        }
        let quiet = now - self.last_change;
        if quiet < DEBOUNCE {
            return Some(DEBOUNCE - quiet);
        }
        let _ = self.jobs.send(Job {
            generation: self.generation.load(Ordering::Acquire),
            epoch: self.epoch,
            text: String::from(doc.rope()),
        });
        self.requested = Some(self.epoch);
        None
    }

    fn accept(&mut self, doc: &Document, epoch: u64, mut output: ParseOutput) {
        if self.full_epoch.is_some_and(|e| e >= epoch) || epoch > doc.epoch() {
            return;
        }
        if epoch < doc.epoch() && !output.catch_up(self.parser.as_ref(), doc, epoch) {
            return;
        }
        self.output = output;
        self.epoch = doc.epoch();
        self.full_epoch = Some(epoch);
        self.revision = self.revision.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use inkmark_buffer::{Document, Edit, EditKind, Selection};

    use super::*;
    use crate::GfmParser;

    #[test]
    fn revision_changes_only_when_the_output_does() {
        let mut doc = Document::from_text("# A\n");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        let opened = state.revision();
        assert!(opened > 0);
        // reset already asked for a full parse. Waiting for it replaces
        // the placeholder output, so the revision moves once.
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.revision() == opened {
            assert!(Instant::now() < deadline, "parse never landed");
            state.update(&doc);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(state.is_settled());
        let settled = state.revision();
        state.update(&doc);
        assert_eq!(state.revision(), settled);
        doc.apply(
            vec![Edit::insert(3, "b")],
            Selection::caret(3),
            Selection::caret(4),
            EditKind::Typing,
        )
        .unwrap();
        state.update(&doc);
        assert!(state.revision() > settled);
    }

    #[test]
    fn a_sleeping_tab_does_not_wake_and_a_parked_job_is_ignored() {
        use std::sync::atomic::AtomicUsize;

        let mut doc = Document::from_text("# A\n\nParagraph.\n");
        let wakes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&wakes);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.is_settled() {
            assert!(Instant::now() < deadline, "parse never settled");
            state.update(&doc);
            std::thread::sleep(Duration::from_millis(2));
        }
        let settled_wakes = wakes.load(Ordering::Relaxed);
        assert!(settled_wakes > 0);

        state.set_awake(false);
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, " more\n")],
            Selection::caret(end),
            Selection::caret(end),
            EditKind::Other,
        )
        .unwrap();
        // The first update only starts the debounce. The second hands the
        // text to the worker while the tab is asleep.
        state.update(&doc);
        std::thread::sleep(DEBOUNCE + Duration::from_millis(20));
        state.update(&doc);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            settled_wakes,
            "a background parse asked for a frame"
        );
        state.update(&doc);
        assert!(state.is_settled(), "the background parse did not finish");
        assert_eq!(wakes.load(Ordering::Relaxed), settled_wakes);

        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, " again\n")],
            Selection::caret(end),
            Selection::caret(end),
            EditKind::Other,
        )
        .unwrap();
        state.update(&doc);
        std::thread::sleep(DEBOUNCE + Duration::from_millis(20));
        state.update(&doc);
        assert_eq!(state.requested, Some(doc.epoch()));
        state.park_after = Duration::ZERO;
        state.park_if_idle();
        assert!(state.parked);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            settled_wakes,
            "a parked parse asked for a frame"
        );
        state.update(&doc);
        assert!(!state.is_settled(), "a parked result landed");
        state.set_awake(true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.is_settled() {
            assert!(Instant::now() < deadline, "parse did not catch up");
            state.update(&doc);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(wakes.load(Ordering::Relaxed) > settled_wakes);
    }

    /// A job queued behind one that is already running must not start after
    /// the tab is parked. The output must not sit in the channel either.
    #[test]
    fn parking_cancels_a_queued_parse_and_drops_its_output() {
        use std::sync::atomic::AtomicUsize;

        struct Hold {
            calls: Arc<AtomicUsize>,
            started: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }

        impl MarkdownParser for Hold {
            fn parse(&self, src: &str) -> ParseOutput {
                // An edit also reparses on the thread that called `update`.
                // Only the worker thread counts here.
                if std::thread::current().name() != Some("inkmark-parse") {
                    return ParseOutput::unparsed(src.len());
                }
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    self.started.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                ParseOutput::unparsed(src.len())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let mut doc = Document::from_text("# A\n");
        let mut state = ParseState::new(
            Arc::new(Hold {
                calls: Arc::clone(&calls),
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }),
            &doc,
            || {},
        );
        state.update(&doc);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the worker never started");
            std::thread::sleep(Duration::from_millis(1));
        }
        doc.apply(
            vec![Edit::insert(doc.len(), "\n")],
            Selection::caret(doc.len()),
            Selection::caret(doc.len()),
            EditKind::Other,
        )
        .unwrap();
        state.update(&doc);
        std::thread::sleep(DEBOUNCE + Duration::from_millis(20));
        state.update(&doc);
        assert_eq!(state.requested, Some(doc.epoch()));

        state.set_awake(false);
        state.park_after = Duration::ZERO;
        state.park_if_idle();
        release.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a parked job was parsed");
        state.park_if_idle();
        assert!(
            state.results.try_recv().is_err(),
            "a parked output was kept"
        );
    }

    #[test]
    fn retarget_ignores_collapsed_empty_definitions() {
        let mut out = GfmParser.parse("[a]: https://one.example\n\n[a]: https://two.example\n");
        let label = DefinitionLabel::Link("a".into());
        // Simulate rebase collapsing the first definition to an empty range.
        out.definitions[0].range = 0..0;
        out.retarget(&label);
        assert_eq!(
            out.link_defs.get("a").map(String::as_str),
            Some("https://two.example")
        );
        // When all definitions collapse to empty, the label stops resolving.
        out.definitions[1].range = 0..0;
        out.retarget(&label);
        assert!(!out.link_defs.contains_key("a"));
    }

    #[test]
    fn deleting_first_consecutive_duplicate_definition_keeps_second_active() {
        let src = "See [a].\n\n[a]: https://one.example\n[a]: https://two.example\n";
        let mut doc = Document::from_text(src);
        let mut out = GfmParser.parse(src);
        let epoch = doc.epoch();
        let first_start = src.find("[a]: https://one.example").unwrap();
        let first_end = src.find("[a]: https://two.example").unwrap();
        doc.apply(
            vec![Edit::replace(first_start..first_end, "")],
            Selection::caret(first_start),
            Selection::caret(first_start),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, epoch));
        assert_eq!(
            out.link_defs.get("a").map(String::as_str),
            Some("https://two.example")
        );
    }
}
