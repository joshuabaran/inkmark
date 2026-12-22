use std::collections::{HashMap, HashSet};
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
/// Minimum budget charged per reparsed block in `restyle_references`, so
/// thousands of tiny referencing blocks cannot trigger thousands of
/// synchronous parser calls within `LOCAL_REPARSE_LIMIT`.
const RESTYLE_MIN_BLOCK_COST: usize = 128;
/// Per-region byte/visit budget for scanning top-level blocks outside an
/// edited region in `restyle_references`.
const RESTYLE_SCAN_LIMIT: usize = LOCAL_REPARSE_LIMIT * 8;
/// Cumulative scan budget across all `restyle_references` calls in a single
/// `catch_up`, bounding multi-region bursts while reserving >= 32 KiB per region.
const RESTYLE_TOTAL_SCAN_LIMIT: usize = RESTYLE_SCAN_LIMIT * 4;
/// Scan budget charged per block tree entry visited during `restyle_references`,
/// bounding traversal across huge nested containers (e.g. massive tables).
const RESTYLE_BLOCK_VISIT_COST: usize = 32;
/// Catching up through more edits than this is left to the background parse.
const MAX_CATCH_UP_EDITS: usize = 64;

struct RestyleBudget {
    reparse_bytes: usize,
    total_scan_bytes: usize,
}

impl RestyleBudget {
    fn new() -> Self {
        Self {
            reparse_bytes: LOCAL_REPARSE_LIMIT,
            total_scan_bytes: RESTYLE_TOTAL_SCAN_LIMIT,
        }
    }

    fn region_scan_limit(&self, remaining_regions: usize) -> usize {
        RESTYLE_SCAN_LIMIT.min(self.total_scan_bytes / remaining_regions.max(1))
    }
}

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
        let mut restyle_budget = RestyleBudget::new();
        let region_count = merged.len();
        for (i, r) in merged.into_iter().enumerate() {
            self.reparse_local(parser, doc, r, &mut restyle_budget, region_count - i);
        }
        true
    }

    /// Re-parses the top-level blocks around `dirty` (current offsets) in place.
    fn reparse_local(
        &mut self,
        parser: &dyn MarkdownParser,
        doc: &Document,
        dirty: Range<usize>,
        restyle_budget: &mut RestyleBudget,
        remaining_regions: usize,
    ) {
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
        let mut footnote_index = None;
        let (changed, _) =
            self.splice_parsed(parser, doc, region.clone(), true, &mut footnote_index);
        // The region above already has the new styles. References in other
        // blocks still wear the style from the last full parse.
        self.restyle_references(
            parser,
            doc,
            &region,
            &changed,
            restyle_budget,
            remaining_regions,
        );
    }

    /// Parses `region` with stand-in definitions for labels defined outside
    /// it and splices the spans and blocks back. When `update_defs` is set
    /// (the edited region, not a later restyle), definitions inside `region`
    /// are replaced and labels whose resolved definition changed are returned.
    /// Also returns the total byte length passed to `parser.parse` (including
    /// any prefix and stand-in definitions).
    fn splice_parsed(
        &mut self,
        parser: &dyn MarkdownParser,
        doc: &Document,
        region: Range<usize>,
        update_defs: bool,
        footnote_index: &mut Option<HashMap<String, Vec<String>>>,
    ) -> (Vec<DefinitionLabel>, usize) {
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
        if update_defs {
            self.append_standins(&mut text, &region);
        } else {
            self.append_current_standins(&mut text, &region, footnote_index);
        }
        let parsed_bytes = text.len();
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
        (changed, parsed_bytes)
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
                DefinitionLabel::Link(label) => {
                    !refs.links.is_empty() && refs.links.contains(label)
                }
                DefinitionLabel::Footnote(label) => {
                    !refs.footnotes.is_empty()
                        && (refs.footnotes.contains(label.as_str())
                            || refs.footnotes.contains(&normalize_label(label)))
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

    /// Stand-in definitions for an unedited block restyled after
    /// `replace_definitions` has already updated `link_defs` and `footnotes`.
    /// Looks up referenced labels directly instead of scanning all
    /// `self.definitions` on every block.
    fn append_current_standins(
        &self,
        text: &mut String,
        region: &Range<usize>,
        footnote_index: &mut Option<HashMap<String, Vec<String>>>,
    ) {
        let refs = referenced(text);
        if refs.links.is_empty() && refs.footnotes.is_empty() {
            return;
        }
        let start = self
            .definitions
            .partition_point(|d| d.range.start < region.start);
        let inside_defs = &self.definitions[start..];
        let defined_inside = |label: &DefinitionLabel| {
            inside_defs
                .iter()
                .take_while(|d| d.range.start < region.end)
                .any(|d| !d.range.is_empty() && d.range.end <= region.end && &d.label == label)
        };
        let mut emitted = false;
        for label in &refs.links {
            if !self.link_defs.contains_key(label) {
                continue;
            }
            let def_label = DefinitionLabel::Link(label.clone());
            if defined_inside(&def_label) {
                continue;
            }
            let Some(line) = standin_line(&def_label) else {
                continue;
            };
            if !emitted {
                text.push_str("\n\n");
                emitted = true;
            }
            text.push_str(&line);
        }
        if !refs.footnotes.is_empty() && !self.footnotes.is_empty() {
            let index = footnote_index.get_or_insert_with(|| {
                let mut map: HashMap<String, Vec<String>> = HashMap::new();
                for label in &self.footnotes {
                    map.entry(normalize_label(label))
                        .or_default()
                        .push(label.clone());
                }
                map
            });
            let mut seen: HashSet<&str> = HashSet::new();
            for key in &refs.footnotes {
                let Some(labels) = index.get(key) else {
                    continue;
                };
                for label in labels {
                    if !seen.insert(label.as_str()) {
                        continue;
                    }
                    let def_label = DefinitionLabel::Footnote(label.clone());
                    if defined_inside(&def_label) {
                        continue;
                    }
                    let Some(line) = standin_line(&def_label) else {
                        continue;
                    };
                    if !emitted {
                        text.push_str("\n\n");
                        emitted = true;
                    }
                    text.push_str(&line);
                }
            }
        }
    }

    /// Re-parses top-level blocks outside `region` that mention a label whose
    /// definition just changed, so their references gain or lose link and
    /// footnote style without waiting for the full parse.
    ///
    /// Cumulative reparses stay within `budget.reparse_bytes`; outward scanning
    /// is bounded per region and cumulatively across `catch_up`. Any blocks
    /// beyond the budget wait for the background full parse.
    fn restyle_references(
        &mut self,
        parser: &dyn MarkdownParser,
        doc: &Document,
        region: &Range<usize>,
        changed: &[DefinitionLabel],
        budget: &mut RestyleBudget,
        remaining_regions: usize,
    ) {
        if changed.is_empty() || budget.reparse_bytes < RESTYLE_MIN_BLOCK_COST {
            return;
        }
        let initial_scan = budget.region_scan_limit(remaining_regions);
        let mut scan_bytes = initial_scan;
        if scan_bytes < RESTYLE_BLOCK_VISIT_COST {
            return;
        }
        let targets = ChangedLabels::new(changed);
        let mut blocks: Vec<Range<usize>> = Vec::new();
        let mut planned_reparse = 0usize;

        // Interleave outward walks so nearby blocks restyle first and neither side starves.
        {
            let mut before = self.blocks.iter_back_from(region.start);
            let mut after = self.blocks.iter_from(region.end);
            let mut prefer_before = true;
            let mut before_done = false;
            let mut after_done = false;

            loop {
                let (from_before, next) = match (prefer_before, before_done, after_done) {
                    (_, true, true) => break,
                    (true, false, _) | (false, false, true) => {
                        prefer_before = false;
                        match before.next() {
                            Some(b) => (true, b),
                            None => {
                                before_done = true;
                                continue;
                            }
                        }
                    }
                    (false, _, false) | (true, true, false) => {
                        prefer_before = true;
                        match after.next() {
                            Some(b) => (false, b),
                            None => {
                                after_done = true;
                                continue;
                            }
                        }
                    }
                };

                if scan_bytes < RESTYLE_BLOCK_VISIT_COST {
                    break;
                }
                scan_bytes -= RESTYLE_BLOCK_VISIT_COST;

                if next.depth != 0 {
                    continue;
                }
                let outside = if from_before {
                    next.range.end <= region.start
                } else {
                    next.range.start >= region.end
                };
                let range = next.range;
                if !outside || range.is_empty() || range.len() > LOCAL_REPARSE_LIMIT {
                    continue;
                }
                if range.len() > scan_bytes {
                    continue;
                }
                scan_bytes -= range.len();

                if !mentions(&doc.slice(range.clone()), &targets) {
                    continue;
                }
                let min_cost = range.len().max(RESTYLE_MIN_BLOCK_COST);
                if planned_reparse + min_cost > budget.reparse_bytes {
                    break;
                }
                planned_reparse += min_cost;
                blocks.push(range);
            }
        }
        budget.total_scan_bytes -= initial_scan - scan_bytes;

        let mut footnote_index = None;
        for range in blocks {
            let min_cost = range.len().max(RESTYLE_MIN_BLOCK_COST);
            // Execution charges actual `parsed_bytes` (with prefix and stand-ins),
            // which may exceed planned `min_cost`; skipped blocks settle in the background.
            if min_cost > budget.reparse_bytes {
                break;
            }
            // The text of these blocks did not change, so their definitions
            // stay as `replace_definitions` just left them.
            let (_, parsed_bytes) =
                self.splice_parsed(parser, doc, range, false, &mut footnote_index);
            budget.reparse_bytes = budget
                .reparse_bytes
                .saturating_sub(parsed_bytes.max(RESTYLE_MIN_BLOCK_COST));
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

struct ChangedLabels<'a> {
    links: Vec<&'a str>,
    footnotes: Vec<(&'a str, String)>,
}

impl<'a> ChangedLabels<'a> {
    fn new(changed: &'a [DefinitionLabel]) -> Self {
        let mut links = Vec::new();
        let mut footnotes = Vec::new();
        for label in changed {
            match label {
                DefinitionLabel::Link(name) => links.push(name.as_str()),
                DefinitionLabel::Footnote(name) => {
                    footnotes.push((name.as_str(), normalize_label(name)));
                }
            }
        }
        Self { links, footnotes }
    }
}

/// Whether `normalize_label(raw) == normalized`, avoiding heap allocation
/// for ASCII labels.
fn normalized_eq(raw: &str, normalized: &str) -> bool {
    if !raw.is_ascii() || !normalized.is_ascii() {
        return normalize_label(raw) == normalized;
    }
    let mut expected = normalized.bytes();
    let mut words = raw.split_whitespace();
    let Some(first) = words.next() else {
        return expected.next().is_none();
    };
    for b in first.bytes() {
        if expected.next() != Some(b.to_ascii_lowercase()) {
            return false;
        }
    }
    for word in words {
        if expected.next() != Some(b' ') {
            return false;
        }
        for b in word.bytes() {
            if expected.next() != Some(b.to_ascii_lowercase()) {
                return false;
            }
        }
    }
    expected.next().is_none()
}

/// Whether `text` holds a link or footnote reference to one of `changed`.
/// An unclosed `[` reparses the block: missing a real reference leaves the
/// old style up until the full parse.
fn mentions(text: &str, changed: &ChangedLabels<'_>) -> bool {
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
            !changed.footnotes.is_empty()
                && changed
                    .footnotes
                    .iter()
                    .any(|(raw, norm)| *raw == content || normalized_eq(content, norm))
        } else {
            !changed.links.is_empty()
                && changed
                    .links
                    .iter()
                    .any(|norm| normalized_eq(content, norm))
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

    struct CountingParser {
        local_calls: std::sync::atomic::AtomicUsize,
        local_bytes: std::sync::atomic::AtomicUsize,
        worker_calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingParser {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                local_calls: Default::default(),
                local_bytes: Default::default(),
                worker_calls: Default::default(),
            })
        }

        fn reset_local(&self) {
            self.local_calls.store(0, Ordering::SeqCst);
            self.local_bytes.store(0, Ordering::SeqCst);
        }

        fn local_calls(&self) -> usize {
            self.local_calls.load(Ordering::SeqCst)
        }

        fn local_bytes(&self) -> usize {
            self.local_bytes.load(Ordering::SeqCst)
        }
    }

    impl MarkdownParser for CountingParser {
        fn parse(&self, src: &str) -> ParseOutput {
            if std::thread::current().name() == Some("inkmark-parse") {
                self.worker_calls.fetch_add(1, Ordering::SeqCst);
            } else {
                self.local_calls.fetch_add(1, Ordering::SeqCst);
                self.local_bytes.fetch_add(src.len(), Ordering::SeqCst);
            }
            GfmParser.parse(src)
        }
    }

    fn settle_state(state: &mut ParseState, doc: &Document) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !state.is_settled() {
            assert!(Instant::now() < deadline, "parse never settled");
            state.update(doc);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn has_style_in(out: &ParseOutput, range: Range<usize>, style: crate::Style) -> bool {
        out.map
            .spans_in(range)
            .iter()
            .any(|s| s.style.contains(style))
    }

    #[test]
    fn normalized_eq_matches_normalize_label() {
        let cases = [
            ("ref", "ref"),
            ("REF", "ref"),
            ("  Foo \t\n Bar  ", "foo bar"),
            ("", ""),
            ("   ", ""),
            ("a", "a b"),
            ("a b", "a"),
            ("ab", "a b"),
            ("CAFÉ  Lait", "café lait"),
            ("ὈΔΥΣΣΕΎΣ", "ὀδυσσεύς"),
        ];
        for (raw, target) in cases {
            assert_eq!(
                normalized_eq(raw, target),
                normalize_label(raw) == target,
                "raw={raw:?} target={target:?}"
            );
        }
    }

    #[test]
    fn restyle_references_under_budget_restyles_all_link_and_footnote_blocks() {
        use std::fmt::Write as _;

        // 40 referencing paragraphs (~4 KiB total), well under LOCAL_REPARSE_LIMIT.
        let mut src = String::new();
        for i in 0..40 {
            let _ = writeln!(
                src,
                "Paragraph {i:02} references [the link][Ref] and a note[^n] with filler text.\n"
            );
        }
        src.push_str("Tail paragraph.\n\n[ref]: https://example.com\n\n[^n]: Footnote body.\n");

        let mut doc = Document::from_text(&src);
        let mut out = GfmParser.parse(&src);
        let counter = CountingParser::new();

        // Deleting both definitions restyles every referencing block immediately.
        for line in ["[ref]: https://example.com\n", "[^n]: Footnote body.\n"] {
            let whole = String::from(doc.rope());
            let at = whole.find(line).unwrap();
            let since = doc.epoch();
            doc.apply(
                vec![Edit::replace(at..at + line.len(), "")],
                Selection::caret(at),
                Selection::caret(at),
                EditKind::Other,
            )
            .unwrap();
            counter.reset_local();
            assert!(out.catch_up(counter.as_ref(), &doc, since));
            out.map.validate(doc.len()).unwrap();
            // 1 call for the edited region + 40 calls for the 40 referencing paragraphs.
            assert_eq!(counter.local_calls(), 41);
            assert_eq!(out, GfmParser.parse(&String::from(doc.rope())));
        }

        // Adding both definitions back restyles every referencing block immediately.
        let at = doc.len();
        let since = doc.epoch();
        doc.apply(
            vec![Edit::insert(
                at,
                "\n[ref]: https://example.com\n\n[^n]: Footnote body.\n",
            )],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        counter.reset_local();
        assert!(out.catch_up(counter.as_ref(), &doc, since));
        out.map.validate(doc.len()).unwrap();
        assert_eq!(counter.local_calls(), 41);
        assert_eq!(out, GfmParser.parse(&String::from(doc.rope())));
    }

    #[test]
    fn restyle_references_over_budget_bounds_local_work_and_settles() {
        use std::fmt::Write as _;

        // ~200 KiB of referencing paragraphs (> 3x LOCAL_REPARSE_LIMIT), each
        // referencing both a link label and a footnote label.
        let pad = "word ".repeat(190); // ~950 bytes
        let mut src = String::new();
        let count = 200usize;
        for i in 0..count {
            let _ = writeln!(src, "Block {i:03} [ref] [^n] {pad}\n");
        }
        src.push_str("Tail.\n");

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let first_link = src.find("[ref]").unwrap()..src.find("[ref]").unwrap() + "[ref]".len();
        let first_note = src.find("[^n]").unwrap()..src.find("[^n]").unwrap() + "[^n]".len();
        let last_block_start = src.rfind("Block ").unwrap();
        let last_link_at = src[last_block_start..].find("[ref]").unwrap() + last_block_start;
        let last_link = last_link_at..last_link_at + "[ref]".len();
        let last_note_at = src[last_block_start..].find("[^n]").unwrap() + last_block_start;
        let last_note = last_note_at..last_note_at + "[^n]".len();

        // 1) Adding definitions at the end: nearby blocks are restyled locally,
        //    distant overflow blocks wait for the background full parse.
        let at = doc.len();
        doc.apply(
            vec![Edit::insert(
                at,
                "\n[ref]: https://example.com\n\n[^n]: Footnote.\n",
            )],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();
        assert!(!state.is_settled());

        // Local work must be bounded: strictly more than 1 call (nearby blocks
        // were restyled) and far fewer than all 200 blocks.
        let calls = counter.local_calls();
        let bytes = counter.local_bytes();
        assert!(calls > 1, "expected nearby blocks to be restyled locally");
        assert!(
            calls < count / 2,
            "expected local restyles ({calls}) to be bounded below {count}"
        );
        assert!(
            bytes < LOCAL_REPARSE_LIMIT + 4 * 1024,
            "expected local reparsed bytes ({bytes}) to stay bounded near LOCAL_REPARSE_LIMIT ({LOCAL_REPARSE_LIMIT})"
        );
        // Nearby block at the bottom was restyled immediately.
        assert!(has_style_in(
            state.output(),
            last_link.clone(),
            crate::Style::LINK
        ));
        assert!(has_style_in(
            state.output(),
            last_note.clone(),
            crate::Style::FOOTNOTE
        ));
        // Distant block at the top overflowed the budget and waits for full parse.
        assert!(!has_style_in(
            state.output(),
            first_link.clone(),
            crate::Style::LINK
        ));
        assert!(!has_style_in(
            state.output(),
            first_note.clone(),
            crate::Style::FOOTNOTE
        ));

        // Background full parse settles and fixes every deferred block.
        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
        assert!(has_style_in(
            state.output(),
            first_link.clone(),
            crate::Style::LINK
        ));
        assert!(has_style_in(
            state.output(),
            first_note.clone(),
            crate::Style::FOOTNOTE
        ));

        // 2) Deleting both definitions: same bounded local restyle + full settle.
        let whole = String::from(doc.rope());
        let defs_at = whole.find("[ref]: https://example.com").unwrap();
        doc.apply(
            vec![Edit::replace(defs_at..whole.len(), "")],
            Selection::caret(defs_at),
            Selection::caret(defs_at),
            EditKind::Other,
        )
        .unwrap();
        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();
        assert!(!state.is_settled());
        assert!(counter.local_calls() > 1);
        assert!(counter.local_calls() < count / 2);
        // Nearby block loses styles immediately; distant block waits.
        assert!(!has_style_in(state.output(), last_link, crate::Style::LINK));
        assert!(!has_style_in(
            state.output(),
            last_note,
            crate::Style::FOOTNOTE
        ));
        assert!(has_style_in(
            state.output(),
            first_link.clone(),
            crate::Style::LINK
        ));
        assert!(has_style_in(
            state.output(),
            first_note.clone(),
            crate::Style::FOOTNOTE
        ));

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
        assert!(!has_style_in(
            state.output(),
            first_link,
            crate::Style::LINK
        ));
        assert!(!has_style_in(
            state.output(),
            first_note,
            crate::Style::FOOTNOTE
        ));
    }

    #[test]
    fn restyle_references_bounds_many_tiny_blocks() {
        use std::fmt::Write as _;

        // 2,000 tiny 9-byte paragraphs (~18 KiB raw bytes, under LOCAL_REPARSE_LIMIT
        // by byte count alone, but 2,000 separate parser invocations without a
        // per-block floor).
        let mut src = String::new();
        for _ in 0..2_000 {
            let _ = writeln!(src, "See [a].\n");
        }
        src.push_str("End.\n");

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let at = doc.len();
        doc.apply(
            vec![Edit::insert(at, "\n[a]: https://example.com\n")],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();

        let max_restyle_calls = LOCAL_REPARSE_LIMIT / RESTYLE_MIN_BLOCK_COST;
        assert!(
            counter.local_calls() <= 1 + max_restyle_calls,
            "expected <= {} local calls, got {}",
            1 + max_restyle_calls,
            counter.local_calls()
        );
        assert!(counter.local_calls() > 1);

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
    }

    #[test]
    fn restyle_references_unclosed_bracket_blocks_are_bounded_and_settle() {
        use std::fmt::Write as _;

        // 1) Under budget: a nested `[` block like `[![alt](u)][ref]` still
        //    restyles immediately when `[ref]` starts resolving.
        let small = "Look [![alt](img.png)][ref] here.\n\nSpacer.\n\nSpacer.\n\nEnd.\n";
        let mut small_doc = Document::from_text(small);
        let mut small_out = GfmParser.parse(small);
        let since = small_doc.epoch();
        let end = small_doc.len();
        small_doc
            .apply(
                vec![Edit::insert(end, "\n[ref]: https://example.com\n")],
                Selection::caret(end),
                Selection::caret(end),
                EditKind::Other,
            )
            .unwrap();
        assert!(small_out.catch_up(&GfmParser, &small_doc, since));
        assert_eq!(small_out, GfmParser.parse(&String::from(small_doc.rope())));

        // 2) Over budget: 200 ~1 KiB blocks with an unclosed `[` (which
        //    `mentions` conservatively matches) do not trigger an unbounded
        //    reparse storm, and the deferred real reference settles cleanly.
        let pad = "word ".repeat(190);
        let mut src = String::from("Top real reference [ref] here.\n\n");
        for i in 0..200 {
            let _ = writeln!(src, "Block {i:03} has an unclosed [bracket {pad}\n");
        }
        src.push_str("Tail.\n");

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let at = doc.len();
        doc.apply(
            vec![Edit::insert(at, "\n[ref]: https://example.com\n")],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();

        assert!(
            counter.local_calls() < 100,
            "expected unclosed-[ restyles to be bounded, got {} calls ({} bytes)",
            counter.local_calls(),
            counter.local_bytes()
        );
        // The real reference at byte 0 was beyond the budget of unclosed-[ blocks.
        let top_ref = src.find("[ref]").unwrap()..src.find("[ref]").unwrap() + "[ref]".len();
        assert!(!has_style_in(
            state.output(),
            top_ref.clone(),
            crate::Style::LINK
        ));

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
        assert!(has_style_in(state.output(), top_ref, crate::Style::LINK));
    }

    #[test]
    fn restyle_references_large_nonmatching_document_bounds_scan_and_settles() {
        use std::fmt::Write as _;

        // Put > RESTYLE_SCAN_LIMIT of plain prose between the definition at the
        // top and a single `[ref]` at the bottom, so the scan budget stops
        // before reaching the far-away reference.
        let mut src = String::from("Lead paragraph.\n\n");
        let chunk = "Plain prose without any brackets at all in this sentence. ".repeat(16);
        while src.len() < RESTYLE_SCAN_LIMIT + 128 * 1024 {
            let _ = writeln!(src, "{chunk}\n");
        }
        let far_ref_at = src.len() + "Far ".len();
        src.push_str("Far [ref] paragraph.\n");
        let far_ref = far_ref_at..far_ref_at + "[ref]".len();

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let insert = "[ref]: https://example.com\n\n";
        doc.apply(
            vec![Edit::insert(0, insert)],
            Selection::caret(0),
            Selection::caret(insert.len()),
            EditKind::Other,
        )
        .unwrap();
        let shifted_far_ref = far_ref.start + insert.len()..far_ref.end + insert.len();

        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();
        // Only the edited region was parsed locally; the far block past
        // RESTYLE_SCAN_LIMIT was deferred.
        assert_eq!(counter.local_calls(), 1);
        assert!(!has_style_in(
            state.output(),
            shifted_far_ref.clone(),
            crate::Style::LINK
        ));

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
        assert!(has_style_in(
            state.output(),
            shifted_far_ref,
            crate::Style::LINK
        ));
    }

    #[test]
    fn accept_catch_up_with_over_budget_restyle_bounds_work_and_settles() {
        use std::fmt::Write as _;
        use std::sync::{Condvar, Mutex};

        struct GatedCountingParser {
            local_calls: std::sync::atomic::AtomicUsize,
            worker_calls: std::sync::atomic::AtomicUsize,
            hold_call: usize,
            entered: Mutex<bool>,
            released: Mutex<bool>,
            cv: Condvar,
        }

        impl MarkdownParser for GatedCountingParser {
            fn parse(&self, src: &str) -> ParseOutput {
                if std::thread::current().name() == Some("inkmark-parse") {
                    let n = self.worker_calls.fetch_add(1, Ordering::SeqCst);
                    if n == self.hold_call {
                        *self.entered.lock().unwrap() = true;
                        self.cv.notify_all();
                        let mut released = self.released.lock().unwrap();
                        while !*released {
                            released = self.cv.wait(released).unwrap();
                        }
                    }
                } else {
                    self.local_calls.fetch_add(1, Ordering::SeqCst);
                }
                GfmParser.parse(src)
            }
        }

        let pad = "word ".repeat(190);
        let mut src = String::from("Top [ref] [^n] here.\n\n");
        for i in 0..200 {
            let _ = writeln!(src, "Block {i:03} [ref] [^n] {pad}\n");
        }
        src.push_str("Tail.\n");

        // Worker call 0 settles epoch 0; worker call 1 (epoch 1) is held in flight.
        let parser = Arc::new(GatedCountingParser {
            local_calls: Default::default(),
            worker_calls: Default::default(),
            hold_call: 1,
            entered: Mutex::new(false),
            released: Mutex::new(false),
            cv: Condvar::new(),
        });

        let mut doc = Document::from_text(&src);
        let mut state = ParseState::new(parser.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        // Epoch 1: benign edit near the top; dispatch to worker and wait until
        // the worker is mid-parse on epoch 1.
        doc.apply(
            vec![Edit::insert(0, "X")],
            Selection::caret(0),
            Selection::caret(1),
            EditKind::Typing,
        )
        .unwrap();
        state.update(&doc);
        std::thread::sleep(DEBOUNCE + Duration::from_millis(10));
        state.update(&doc);
        {
            let mut entered = parser.entered.lock().unwrap();
            while !*entered {
                entered = parser.cv.wait(entered).unwrap();
            }
        }

        // Epoch 2 (while epoch 1 is in flight): add link + footnote definitions
        // at the end so catching up epoch 1 -> epoch 2 triggers restyle_references.
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(
                end,
                "\n[ref]: https://example.com\n\n[^n]: Footnote.\n",
            )],
            Selection::caret(end),
            Selection::caret(end),
            EditKind::Other,
        )
        .unwrap();
        state.update(&doc);
        assert!(!state.is_settled());

        // Release epoch 1 and wait until `accept` consumes it (calling `catch_up`
        // from epoch 1 to epoch 2, which runs `restyle_references` under budget).
        parser.local_calls.store(0, Ordering::SeqCst);
        *parser.released.lock().unwrap() = true;
        parser.cv.notify_all();
        let deadline = Instant::now() + Duration::from_secs(30);
        while state.full_epoch != Some(1) {
            assert!(Instant::now() < deadline, "epoch 1 result never accepted");
            // Keep epoch 2 debounced until epoch 1 lands, so `accept` catches
            // epoch 1 up through epoch 2 before epoch 2 is even dispatched.
            state.last_change = Instant::now();
            state.update(&doc);
            std::thread::sleep(Duration::from_millis(2));
        }

        let accept_calls = parser.local_calls.load(Ordering::SeqCst);
        assert!(
            accept_calls > 1 && accept_calls < 100,
            "expected bounded restyle calls in accept catch_up, got {accept_calls}"
        );
        // Epoch 1 is older than epoch 2, so the state is NOT settled yet and
        // must still schedule the full parse for epoch 2.
        assert!(!state.is_settled());

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
    }

    #[test]
    fn restyle_references_preserves_other_definitions_and_case_folded_footnotes() {
        use std::fmt::Write as _;

        // Many unrelated definitions plus a case-folded footnote and a
        // self-contained definition inside a blockquote block.
        let mut src = String::from(
            "Keep [other] and [^Note] alongside [target].\n\n\
             > [local]: https://local.example\n>\n> Use [local] and [target].\n\n\
             [^NOTE]: Existing footnote.\n\n",
        );
        for i in 0..200 {
            let _ = writeln!(src, "[d{i}]: https://example.com/{i}");
        }
        src.push_str("\n[other]: https://other.example\n\nEnd.\n");

        let mut doc = Document::from_text(&src);
        let mut out = GfmParser.parse(&src);
        let end = doc.len();
        let since = doc.epoch();
        doc.apply(
            vec![Edit::insert(end, "\n[target]: https://target.example\n")],
            Selection::caret(end),
            Selection::caret(end),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, since));
        assert_eq!(out, GfmParser.parse(&String::from(doc.rope())));
    }

    #[test]
    fn restyle_references_oversized_scan_candidate_does_not_abort_opposite_side() {
        use std::fmt::Write as _;

        // Consume ~500 KiB symmetrically on both sides of the middle edit so
        // ~22 KiB of scan budget remains when the outward walk reaches a ~40 KiB
        // candidate on the `before` side (<= LOCAL_REPARSE_LIMIT, > remaining
        // scan_bytes). Skipping that candidate must not zero scan_bytes or abort
        // the opposite (`after`) side's small matching block.
        let oversized_pad = "word ".repeat(8_000); // ~40 KiB
        let filler = "plain ".repeat(1_666); // ~10 KiB
        let pairs = 25usize;

        let mut src = String::new();
        let big_before_ref_at = "Big ".len();
        let _ = writeln!(src, "Big [ref] {oversized_pad}\n");
        for _ in 0..pairs {
            let _ = writeln!(src, "{filler}\n");
        }
        src.push_str("Before neighbor.\n\n");
        let edit_at = src.len();
        src.push_str("Middle anchor.\n\nAfter neighbor.\n\n");
        for _ in 0..pairs {
            let _ = writeln!(src, "{filler}\n");
        }
        let small_after_ref_at = src.len() + "Small ".len();
        src.push_str("Small [ref] after.\n");

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let insert = "[ref]: https://example.com\n\n";
        doc.apply(
            vec![Edit::insert(edit_at, insert)],
            Selection::caret(edit_at),
            Selection::caret(edit_at + insert.len()),
            EditKind::Other,
        )
        .unwrap();

        let big_before_ref = big_before_ref_at..big_before_ref_at + "[ref]".len();
        let small_after_ref =
            small_after_ref_at + insert.len()..small_after_ref_at + insert.len() + "[ref]".len();

        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();
        assert!(!state.is_settled());

        // 1 call for the edited middle region + 1 call for the small `after` block.
        assert_eq!(counter.local_calls(), 2);
        assert!(has_style_in(
            state.output(),
            small_after_ref.clone(),
            crate::Style::LINK
        ));
        assert!(!has_style_in(
            state.output(),
            big_before_ref.clone(),
            crate::Style::LINK
        ));

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
        assert!(has_style_in(
            state.output(),
            small_after_ref,
            crate::Style::LINK
        ));
        assert!(has_style_in(
            state.output(),
            big_before_ref,
            crate::Style::LINK
        ));
    }

    #[test]
    fn restyle_references_second_catch_up_region_scans_after_first_exhausts_scan() {
        use std::fmt::Write as _;

        // Two non-overlapping definition edits in a single `catch_up`: the first
        // region is surrounded by > RESTYLE_SCAN_LIMIT of non-matching prose and
        // exhausts its scan budget; the second region still scans its own
        // neighborhood and restyles its nearby reference immediately.
        let mut src = String::from("Top anchor.\n\nTop spacer.\n\n");
        let chunk = "Plain prose without any brackets at all in this sentence. ".repeat(16);
        while src.len() < RESTYLE_SCAN_LIMIT + 128 * 1024 {
            let _ = writeln!(src, "{chunk}\n");
        }
        let far_a_at = src.len() + "Far ".len();
        src.push_str("Far [a] reference.\n\n");
        let nearby_b_at = src.len() + "Nearby ".len();
        src.push_str(
            "Nearby [b] reference.\n\nBottom spacer one.\n\nBottom spacer two.\n\nBottom anchor.\n",
        );

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let insert_a = "[a]: https://a.example\n\n";
        doc.apply(
            vec![Edit::insert(0, insert_a)],
            Selection::caret(0),
            Selection::caret(insert_a.len()),
            EditKind::Other,
        )
        .unwrap();
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, "\n[b]: https://b.example\n")],
            Selection::caret(end),
            Selection::caret(end),
            EditKind::Other,
        )
        .unwrap();

        let far_a = far_a_at + insert_a.len()..far_a_at + insert_a.len() + "[a]".len();
        let nearby_b = nearby_b_at + insert_a.len()..nearby_b_at + insert_a.len() + "[b]".len();

        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();
        assert!(!state.is_settled());

        // 2 edited regions + 1 nearby `[b]` restyle; `[a]` stayed beyond region 1's scan limit.
        assert_eq!(counter.local_calls(), 3);
        assert!(has_style_in(
            state.output(),
            nearby_b.clone(),
            crate::Style::LINK
        ));
        assert!(!has_style_in(
            state.output(),
            far_a.clone(),
            crate::Style::LINK
        ));

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
        assert!(has_style_in(state.output(), nearby_b, crate::Style::LINK));
        assert!(has_style_in(state.output(), far_a, crate::Style::LINK));
    }

    #[test]
    fn restyle_references_shares_reparse_budget_across_catch_up_regions() {
        use std::fmt::Write as _;

        // Two non-overlapping definition edits in one `catch_up`, each surrounded
        // by > LOCAL_REPARSE_LIMIT of matching blocks. Cumulative reparsed bytes
        // stay bounded by the shared `reparse_bytes` budget, and deferred blocks
        // settle on the background full parse.
        let pad = "word ".repeat(190); // ~950 bytes
        let mut src = String::from("Top anchor.\n\nTop spacer.\n\n");
        for i in 0..100 {
            let _ = writeln!(src, "Alpha {i:03} [a] {pad}\n");
        }
        src.push_str("Middle divider.\n\n");
        for i in 0..100 {
            let _ = writeln!(src, "Beta {i:03} [b] {pad}\n");
        }
        src.push_str("Bottom spacer.\n\nBottom anchor.\n");

        let mut doc = Document::from_text(&src);
        let counter = CountingParser::new();
        let mut state = ParseState::new(counter.clone(), &doc, || {});
        settle_state(&mut state, &doc);

        let insert_a = "[a]: https://a.example\n\n";
        doc.apply(
            vec![Edit::insert(0, insert_a)],
            Selection::caret(0),
            Selection::caret(insert_a.len()),
            EditKind::Other,
        )
        .unwrap();
        let end = doc.len();
        doc.apply(
            vec![Edit::insert(end, "\n[b]: https://b.example\n")],
            Selection::caret(end),
            Selection::caret(end),
            EditKind::Other,
        )
        .unwrap();

        counter.reset_local();
        state.update(&doc);
        state.output().map.validate(doc.len()).unwrap();
        assert!(!state.is_settled());

        assert!(
            counter.local_calls() > 2 && counter.local_calls() < 100,
            "expected bounded local calls across both regions, got {}",
            counter.local_calls()
        );
        assert!(
            counter.local_bytes() < LOCAL_REPARSE_LIMIT + 8 * 1024,
            "expected shared reparse_bytes cap near LOCAL_REPARSE_LIMIT ({LOCAL_REPARSE_LIMIT}), got {}",
            counter.local_bytes()
        );

        settle_state(&mut state, &doc);
        assert_eq!(state.output(), &GfmParser.parse(&String::from(doc.rope())));
    }
}
