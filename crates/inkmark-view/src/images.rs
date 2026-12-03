//! Images for the live view, decoded off the UI thread and kept as textures.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use egui::{ColorImage, TextureHandle, TextureOptions, Vec2, vec2};

/// Larger images are scaled down to this many pixels on their longest side
/// (or the GPU's texture limit, if smaller).
const MAX_DIMENSION: u32 = 4096;
/// Hard ceiling on decoded raster width or height before any pixel allocation.
const MAX_DECODE_DIMENSION: u32 = 16_384;
/// Hard ceiling on decoded raster pixel count (32 MP = 128 MiB RGBA, matching
/// `TEXTURE_BUDGET`) checked via header dimensions before full decode.
const MAX_DECODE_PIXELS: u64 = 32 * 1024 * 1024;
/// Files bigger than this aren't decoded.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Decoded textures kept at once. One 4096² image is 64 MiB, so this holds
/// two of those and then the least recently shown one is dropped.
const TEXTURE_BUDGET: usize = 128 * 1024 * 1024;
/// How long resolved `(canonical_path, stamp)` results are reused before
/// re-checking the filesystem on the UI thread (matches the 1s disk check).
const STAT_TTL: Duration = Duration::from_secs(1);
/// Maximum cached path-resolution entries before pruning expired ones.
const RESOLVED_CACHE_CAP: usize = 512;

/// What the live view can show for an image right now.
#[derive(Clone)]
pub(crate) enum ImageSlot {
    Loading,
    Ready {
        texture: TextureHandle,
        size: Vec2,
    },
    Failed(String),
    /// http(s) and data URLs: not fetched in the MVP.
    Remote,
}

enum State {
    Loading,
    Ready(TextureHandle, Vec2),
    Failed(String),
}

/// Modification time, length, inode identity, and status-change time. A missing
/// file has none, so creating or replacing it produces a different stamp and
/// triggers a fresh decode.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    file_id: (u64, u64),
    changed: (i64, i64),
}

impl Stamp {
    fn missing() -> Self {
        Self {
            modified: None,
            len: 0,
            file_id: (0, 0),
            changed: (0, 0),
        }
    }
}

struct Job {
    path: PathBuf,
    stamp: Stamp,
}

struct ResolvedPath {
    canon: PathBuf,
    stamp: Stamp,
    checked_at: Instant,
}

struct Entry {
    stamp: Stamp,
    /// When `stamp` was last verified on disk, so a stale cached alias
    /// (e.g. `./pic.png` vs `pic.png`) never rolls back a newer stamp.
    checked_at: Instant,
    state: State,
    bytes: usize,
    /// Tabs that have asked for this image and not been closed or reloaded.
    users: HashSet<u64>,
    /// Bumped on each request. Eviction drops the smallest first.
    used: u64,
    /// Frame number on which this entry was last requested, used to avoid
    /// evicting images currently visible on screen.
    last_seen_frame: u64,
}

struct Inner {
    map: HashMap<PathBuf, Entry>,
    resolved: HashMap<PathBuf, ResolvedPath>,
    bytes: usize,
    clock: u64,
    frame: u64,
    budget: usize,
    stat_ttl: Duration,
}

struct Shared {
    inner: Mutex<Inner>,
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    /// Tab whose images are decoded before the others.
    active: AtomicU64,
    paused: AtomicBool,
    closed: AtomicBool,
    /// `ImageCache` clones. The worker does not count, so the last clone
    /// can stop it.
    owners: AtomicUsize,
    #[cfg(test)]
    identify_calls: AtomicUsize,
}

/// One decoder and one texture map. Clone it into every live view so an
/// image used by two documents is decoded once. The key is the canonical
/// path plus the file's stamp, so a renamed link is not decoded twice and
/// a replaced file is decoded again. Closing a tab drops images nobody
/// else is showing. Past the byte budget, the least recently shown image
/// that is not on screen is dropped. The tab on screen is decoded first.
pub struct ImageCache {
    shared: Arc<Shared>,
}

impl Clone for ImageCache {
    fn clone(&self) -> Self {
        self.shared.owners.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for ImageCache {
    fn drop(&mut self) {
        if self.shared.owners.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.closed.store(true, Ordering::Release);
            self.shared.cv.notify_all();
        }
    }
}

impl ImageCache {
    pub fn new(ctx: &egui::Context) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                resolved: HashMap::new(),
                bytes: 0,
                clock: 0,
                frame: 0,
                budget: TEXTURE_BUDGET,
                stat_ttl: STAT_TTL,
            }),
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            active: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            owners: AtomicUsize::new(1),
            #[cfg(test)]
            identify_calls: AtomicUsize::new(0),
        });
        let worker = Arc::clone(&shared);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("inkmark-images".into())
            .spawn(move || serve(worker, ctx))
            .expect("spawn image thread");
        Self { shared }
    }

    /// Marks the start of a paint frame so eviction protects every image
    /// requested during the active frame (plus a one-frame grace window)
    /// instead of thrashing when visible images exceed the byte budget, and
    /// immediately reclaims entries that have aged out of the grace window.
    pub fn begin_frame(&self) {
        let mut inner = self.shared.inner.lock().expect("image cache poisoned");
        inner.frame = inner.frame.wrapping_add(1).max(1);
        if inner.bytes > inner.budget {
            let active = self.shared.active.load(Ordering::Acquire);
            evict(&mut inner, Path::new(""), active);
        }
    }

    /// Drops cached path-stat entries so the next request re-checks the
    /// filesystem immediately.
    pub fn invalidate_stats(&self) {
        self.shared
            .inner
            .lock()
            .expect("image cache poisoned")
            .resolved
            .clear();
    }

    /// The tab on screen. Its queued images move ahead of the others.
    pub fn set_active(&self, user: u64) {
        if self.shared.active.swap(user, Ordering::AcqRel) == user {
            return;
        }
        let wanted: HashSet<PathBuf> = {
            let inner = self.shared.inner.lock().expect("image cache poisoned");
            inner
                .map
                .iter()
                .filter(|(_, entry)| {
                    entry.users.contains(&user) && matches!(entry.state, State::Loading)
                })
                .map(|(path, _)| path.clone())
                .collect()
        };
        let mut queue = self.shared.queue.lock().expect("image queue poisoned");
        let mut jobs: Vec<Job> = queue.drain(..).collect();
        // Stable: the active tab's jobs stay in their own order, in front.
        jobs.sort_by_key(|job| usize::from(!wanted.contains(&job.path)));
        *queue = jobs.into();
        self.shared.cv.notify_all();
    }

    /// The tab closed, or its document was replaced. Images nobody else is
    /// showing are dropped, and their queued decodes are not started.
    pub fn release_user(&self, user: u64) {
        let mut drop_paths = Vec::new();
        {
            let mut inner = self.shared.inner.lock().expect("image cache poisoned");
            let mut dropped = 0;
            inner.map.retain(|path, entry| {
                entry.users.remove(&user);
                if entry.users.is_empty() {
                    dropped += entry.bytes;
                    drop_paths.push(path.clone());
                    false
                } else {
                    true
                }
            });
            inner.bytes = inner.bytes.saturating_sub(dropped);
            if !drop_paths.is_empty() {
                let Inner { map, resolved, .. } = &mut *inner;
                resolved.retain(|_, r| map.contains_key(&r.canon));
            }
        }
        if drop_paths.is_empty() {
            return;
        }
        let mut queue = self.shared.queue.lock().expect("image queue poisoned");
        queue.retain(|job| !drop_paths.iter().any(|path| path == &job.path));
    }

    /// The image at `dest` (as written in the Markdown), relative to `base`
    /// (the document's folder). The first request starts loading it. `user`
    /// is the tab, so closing that tab can drop the image.
    pub(crate) fn get(&self, dest: &str, base: Option<&Path>, user: u64) -> ImageSlot {
        let Some(raw_path) = resolve(dest, base) else {
            return ImageSlot::Remote;
        };

        // Fast path: reuse a fresh cached `(canonical_path, stamp)` without any
        // filesystem syscalls, and return the slot under the same single lock.
        let now = Instant::now();
        {
            let mut inner = self.shared.inner.lock().expect("image cache poisoned");
            if let Some(resolved) = inner.resolved.get(&raw_path)
                && now.saturating_duration_since(resolved.checked_at) < inner.stat_ttl
            {
                let canon = resolved.canon.clone();
                let cached_stamp = resolved.stamp;
                let cached_at = resolved.checked_at;
                let active = self.shared.active.load(Ordering::Acquire) == user;
                inner.clock = inner.clock.wrapping_add(1);
                let used = inner.clock;
                let frame = inner.frame;
                if let Some(entry) = inner.map.get_mut(&canon)
                    && (entry.stamp == cached_stamp || entry.checked_at >= cached_at)
                {
                    let newer = (entry.stamp, entry.checked_at);
                    entry.used = used;
                    entry.last_seen_frame = frame;
                    entry.users.insert(user);
                    let promote = matches!(entry.state, State::Loading) && active;
                    let slot = slot_of(entry);
                    if newer.0 != cached_stamp
                        && let Some(resolved) = inner.resolved.get_mut(&raw_path)
                    {
                        resolved.stamp = newer.0;
                        resolved.checked_at = newer.1;
                    }
                    drop(inner);
                    if promote {
                        self.promote(&canon);
                    }
                    return slot;
                }
                // Evicted since it was resolved, or cached stamp is strictly newer:
                // queue using the cached identity while preserving existing users.
                let mut users = HashSet::from([user]);
                if let Some(old) = inner.map.remove(&canon) {
                    inner.bytes = inner.bytes.saturating_sub(old.bytes);
                    users.extend(old.users);
                }
                inner.map.insert(
                    canon.clone(),
                    Entry {
                        stamp: cached_stamp,
                        checked_at: cached_at,
                        state: State::Loading,
                        bytes: 0,
                        users,
                        used,
                        last_seen_frame: frame,
                    },
                );
                drop(inner);
                self.enqueue(
                    Job {
                        path: canon,
                        stamp: cached_stamp,
                    },
                    user,
                );
                return ImageSlot::Loading;
            }
        }

        // Slow path (first lookup or TTL expired): run canonicalize + metadata
        // outside the mutex so disk latency never blocks the worker or other tabs.
        #[cfg(test)]
        self.shared.identify_calls.fetch_add(1, Ordering::Relaxed);
        let (path, stamp) = identify(raw_path.clone());
        let checked_at = Instant::now();
        let (slot, promote) = {
            let mut inner = self.shared.inner.lock().expect("image cache poisoned");
            if inner.resolved.len() >= RESOLVED_CACHE_CAP {
                let ttl = inner.stat_ttl;
                inner
                    .resolved
                    .retain(|_, r| checked_at.saturating_duration_since(r.checked_at) < ttl);
                if inner.resolved.len() >= RESOLVED_CACHE_CAP {
                    inner.resolved.clear();
                }
            }
            let replace_resolved = inner
                .resolved
                .get(&raw_path)
                .is_none_or(|prev| checked_at >= prev.checked_at);
            if replace_resolved {
                inner.resolved.insert(
                    raw_path,
                    ResolvedPath {
                        canon: path.clone(),
                        stamp,
                        checked_at,
                    },
                );
            }
            let active = self.shared.active.load(Ordering::Acquire) == user;
            inner.clock = inner.clock.wrapping_add(1);
            let used = inner.clock;
            let frame = inner.frame;
            if let Some(entry) = inner.map.get_mut(&path)
                && (entry.stamp == stamp || entry.checked_at > checked_at)
            {
                if entry.stamp == stamp {
                    entry.checked_at = entry.checked_at.max(checked_at);
                }
                entry.used = used;
                entry.last_seen_frame = frame;
                entry.users.insert(user);
                let promote = matches!(entry.state, State::Loading) && active;
                (slot_of(entry), promote)
            } else {
                for r in inner.resolved.values_mut() {
                    if r.canon == path && checked_at >= r.checked_at {
                        r.stamp = stamp;
                        r.checked_at = checked_at;
                    }
                }
                let mut users = HashSet::from([user]);
                if let Some(old) = inner.map.remove(&path) {
                    inner.bytes = inner.bytes.saturating_sub(old.bytes);
                    users.extend(old.users);
                }
                inner.map.insert(
                    path.clone(),
                    Entry {
                        stamp,
                        checked_at,
                        state: State::Loading,
                        bytes: 0,
                        users,
                        used,
                        last_seen_frame: frame,
                    },
                );
                drop(inner);
                self.enqueue(Job { path, stamp }, user);
                return ImageSlot::Loading;
            }
        };
        if promote {
            self.promote(&path);
        }
        slot
    }

    fn enqueue(&self, job: Job, user: u64) {
        let active = self.shared.active.load(Ordering::Acquire) == user;
        let mut queue = self.shared.queue.lock().expect("image queue poisoned");
        if let Some(existing) = queue.iter().position(|queued| queued.path == job.path) {
            queue[existing].stamp = job.stamp;
            if active {
                let job = queue.remove(existing).expect("position just found");
                queue.push_front(job);
            }
        } else if active {
            queue.push_front(job);
        } else {
            queue.push_back(job);
        }
        self.shared.cv.notify_one();
    }

    fn promote(&self, path: &Path) {
        let mut queue = self.shared.queue.lock().expect("image queue poisoned");
        if let Some(index) = queue.iter().position(|job| job.path == path) {
            let job = queue.remove(index).expect("position just found");
            queue.push_front(job);
        }
    }

    #[cfg(test)]
    fn stored(&self) -> usize {
        self.shared
            .inner
            .lock()
            .expect("image cache poisoned")
            .map
            .len()
    }

    #[cfg(test)]
    fn set_budget(&self, budget: usize) {
        self.shared
            .inner
            .lock()
            .expect("image cache poisoned")
            .budget = budget;
    }

    #[cfg(test)]
    fn set_stat_ttl(&self, ttl: Duration) {
        self.shared
            .inner
            .lock()
            .expect("image cache poisoned")
            .stat_ttl = ttl;
    }

    #[cfg(test)]
    fn resident_bytes(&self) -> usize {
        self.shared
            .inner
            .lock()
            .expect("image cache poisoned")
            .bytes
    }

    #[cfg(test)]
    fn pause(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
        self.shared.cv.notify_all();
    }

    #[cfg(test)]
    fn queued(&self) -> Vec<PathBuf> {
        self.shared
            .queue
            .lock()
            .expect("image queue poisoned")
            .iter()
            .map(|job| job.path.clone())
            .collect()
    }

    #[cfg(test)]
    fn identify_calls(&self) -> usize {
        self.shared.identify_calls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn expire_resolved(&self, dest: &str, base: Option<&Path>) {
        if let Some(raw_path) = resolve(dest, base) {
            self.shared
                .inner
                .lock()
                .expect("image cache poisoned")
                .resolved
                .remove(&raw_path);
        }
    }
}

fn slot_of(entry: &Entry) -> ImageSlot {
    match &entry.state {
        State::Loading => ImageSlot::Loading,
        State::Ready(texture, size) => ImageSlot::Ready {
            texture: texture.clone(),
            size: *size,
        },
        State::Failed(e) => ImageSlot::Failed(e.clone()),
    }
}

fn serve(shared: Arc<Shared>, ctx: egui::Context) {
    while let Some(job) = next_job(&shared) {
        if !still_wanted(&shared, &job) {
            continue;
        }
        let max_side = ctx.input(|i| i.max_texture_side) as u32;
        // A decoder bug on a bad file must not take the thread down.
        let decoded = crate::catch_decoder_panic(|| decode(&job.path, MAX_DIMENSION.min(max_side)))
            .unwrap_or_else(|_| Err("the image decoder crashed on this file".into()));
        if !still_wanted(&shared, &job) {
            continue;
        }
        let built = match decoded {
            Ok(image) => {
                let bytes = image.width() * image.height() * 4;
                let size = vec2(image.width() as f32, image.height() as f32);
                let name = job.path.display().to_string();
                let texture = ctx.load_texture(name, image, TextureOptions::LINEAR);
                Ok((texture, size, bytes))
            }
            Err(e) => Err(e),
        };
        let wake = publish(&shared, &job, built);
        if wake {
            ctx.request_repaint();
        }
    }
}

/// The next job whose tab is still waiting, or `None` when the cache is gone.
fn next_job(shared: &Shared) -> Option<Job> {
    let mut queue = shared.queue.lock().expect("image queue poisoned");
    loop {
        if shared.closed.load(Ordering::Acquire) {
            return None;
        }
        if shared.paused.load(Ordering::Acquire) {
            let (guard, _) = shared
                .cv
                .wait_timeout(queue, std::time::Duration::from_millis(2))
                .expect("image queue poisoned");
            queue = guard;
            continue;
        }
        if let Some(job) = queue.pop_front() {
            return Some(job);
        }
        if shared.closed.load(Ordering::Acquire) {
            return None;
        }
        queue = shared.cv.wait(queue).expect("image queue poisoned");
    }
}

fn still_wanted(shared: &Shared, job: &Job) -> bool {
    let inner = shared.inner.lock().expect("image cache poisoned");
    matches!(
        inner.map.get(&job.path),
        Some(entry) if entry.stamp == job.stamp && matches!(entry.state, State::Loading)
    )
}

/// Stores a finished decode. Returns whether the tab on screen is waiting
/// for it. A hidden tab's completion does not ask for a frame, and neither
/// does a job whose tab closed while it was decoding.
fn publish(
    shared: &Shared,
    job: &Job,
    built: Result<(TextureHandle, Vec2, usize), String>,
) -> bool {
    let mut inner = shared.inner.lock().expect("image cache poisoned");
    let Some(entry) = inner.map.get_mut(&job.path) else {
        return false;
    };
    if entry.stamp != job.stamp || !matches!(entry.state, State::Loading) {
        return false;
    }
    let active = shared.active.load(Ordering::Acquire);
    let wake = entry.users.contains(&active);
    let (bytes, ready) = match built {
        Ok((texture, size, bytes)) => {
            entry.state = State::Ready(texture, size);
            entry.bytes = bytes;
            (bytes, true)
        }
        Err(error) => {
            let bytes = error.len();
            entry.bytes = bytes;
            entry.state = State::Failed(error);
            (bytes, false)
        }
    };
    inner.bytes += bytes;
    if ready {
        evict(&mut inner, &job.path, active);
    }
    wake
}

/// Drops the least recently shown images until `budget`. The image just
/// decoded stays, anything still loading stays, and images requested on the
/// active tab during the current or immediately preceding frame stay (the
/// one-frame grace avoids evicting visible images if a worker finishes between
/// `begin_frame()` and `paint()`, while preventing decode/evict thrashing when
/// visible images exceed `budget`). Visible active-tab textures may therefore
/// temporarily exceed `budget` without a hard secondary ceiling, and are
/// reclaimed by `begin_frame()` as soon as they leave the grace window. An
/// off-screen image on the active tab is dropped only after hidden tabs' images.
fn evict(inner: &mut Inner, protect: &Path, active: u64) {
    let frame = inner.frame;
    while inner.bytes > inner.budget {
        let victim = inner
            .map
            .iter()
            .filter(|(path, entry)| {
                let visible_now = frame > 0
                    && entry.last_seen_frame > 0
                    && entry.last_seen_frame.saturating_add(1) >= frame
                    && entry.users.contains(&active);
                *path != protect && !matches!(entry.state, State::Loading) && !visible_now
            })
            .min_by_key(|(_, entry)| (u8::from(entry.users.contains(&active)), entry.used))
            .map(|(path, _)| path.clone());
        let Some(path) = victim else {
            break;
        };
        if let Some(entry) = inner.map.remove(&path) {
            inner.bytes = inner.bytes.saturating_sub(entry.bytes);
        }
    }
}

/// Canonical path when the file exists, so two links to one file share an
/// entry. Otherwise a lexical absolute path, with `.` and `..` collapsed.
fn identify(path: PathBuf) -> (PathBuf, Stamp) {
    match fs::canonicalize(&path) {
        Ok(canon) => {
            let stamp = stamp_of(&canon);
            (canon, stamp)
        }
        Err(_) => {
            let path = lexical_normal(&path);
            let stamp = stamp_of(&path);
            (path, stamp)
        }
    }
}

fn stamp_of(path: &Path) -> Stamp {
    use std::os::unix::fs::MetadataExt;

    match fs::metadata(path) {
        Ok(meta) => Stamp {
            modified: meta.modified().ok(),
            len: meta.len(),
            file_id: (meta.dev(), meta.ino()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        },
        Err(_) => Stamp::missing(),
    }
}

fn lexical_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // `/..` stays at the root. A relative path may still climb.
                Some(Component::RootDir) => {}
                _ => out.push(component),
            },
            other => out.push(other),
        }
    }
    out
}

/// A local path for `dest`, or `None` for remote URLs.
pub(crate) fn resolve(dest: &str, base: Option<&Path>) -> Option<PathBuf> {
    let dest = dest.trim();
    let path = if dest
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        &dest[7..]
    } else if dest.contains("://")
        || dest
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        return None;
    } else {
        dest
    };
    let path = PathBuf::from(percent_decode(path));
    Some(match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    })
}

/// Decodes `%XX` escapes (e.g. `%20`); anything malformed is kept as is.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
            && let Some(byte) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn check_regular_image(meta: &fs::Metadata) -> Result<(), String> {
    if meta.is_dir() {
        return Err("path is a folder".to_owned());
    }
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{} MB is too large to show",
            meta.len() / (1024 * 1024)
        ));
    }
    Ok(())
}

/// Opens `path` once without blocking on FIFOs or acquiring a controlling tty,
/// verifies on the open fd that it is a regular file within `MAX_FILE_BYTES`,
/// and reads at most `MAX_FILE_BYTES` bytes.
fn read_image_bytes(path: &Path) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let map_open_err = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => "file not found".to_owned(),
        _ => e.to_string(),
    };
    // Pre-check avoids open(2) side effects on device nodes; post-open fstat
    // closes any TOCTOU path swap.
    check_regular_image(&fs::metadata(path).map_err(map_open_err)?)?;

    let flags = (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY).bits() as i32;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(map_open_err)?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    check_regular_image(&meta)?;

    if let Ok(cur) = rustix::fs::fcntl_getfl(&file) {
        let _ = rustix::fs::fcntl_setfl(&file, cur.difference(rustix::fs::OFlags::NONBLOCK));
    }

    let cap = usize::try_from(meta.len().min(MAX_FILE_BYTES)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "image is larger than {} MB",
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    Ok(bytes)
}

fn decode(path: &Path, max_side: u32) -> Result<ColorImage, String> {
    let bytes = read_image_bytes(path)?;
    if is_svg(path) {
        return decode_svg(bytes, max_side);
    }
    let probe = image::ImageReader::new(Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let (w, h) = probe.into_dimensions().map_err(|e| e.to_string())?;
    if w == 0 || h == 0 {
        return Err("image has zero dimensions".to_owned());
    }
    if w > MAX_DECODE_DIMENSION || h > MAX_DECODE_DIMENSION {
        return Err(format!(
            "image dimensions {w}×{h} exceed maximum {MAX_DECODE_DIMENSION}"
        ));
    }
    if (w as u64).saturating_mul(h as u64) > MAX_DECODE_PIXELS {
        return Err(format!("image pixel count {w}×{h} is too large to decode"));
    }

    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(TEXTURE_BUDGET as u64);

    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    reader.limits(limits);
    let image = reader.decode().map_err(|e| e.to_string())?;
    let image = if image.width() > max_side || image.height() > max_side {
        image.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// SVGs go by extension (`.svg`, `.svgz`); the raster decoder guesses
/// from the bytes.
fn is_svg(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"))
}

/// Renders an SVG at its own size (scaled down to `max_side`), with text
/// in the system's fonts. It can't reach other files: `<image href>`
/// paths aren't loaded (an SVG in a note mustn't read whatever the user can),
/// and embedded raster images aren't drawn. `.svgz` is inflated here, with
/// the same size cap as other files.
fn decode_svg(mut data: Vec<u8>, max_side: u32) -> Result<ColorImage, String> {
    use resvg::{tiny_skia, usvg};

    // Loading the system fonts is slow; once per run is enough.
    static FONTS: std::sync::OnceLock<Arc<usvg::fontdb::Database>> = std::sync::OnceLock::new();
    let fontdb = FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone();
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut inflated = Vec::new();
        flate2::read::GzDecoder::new(data.as_slice())
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut inflated)
            .map_err(|e| format!("not a valid .svgz: {e}"))?;
        if inflated.len() as u64 > MAX_FILE_BYTES {
            return Err("the SVG is too large once unpacked".into());
        }
        data = inflated;
    }
    let options = usvg::Options {
        fontdb,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree =
        usvg::Tree::from_data(&data, &options).map_err(|e| format!("not a valid SVG: {e}"))?;
    let size = tree.size();
    if size.width() <= 0.0 || size.height() <= 0.0 {
        return Err("the SVG has no size".into());
    }
    let scale = (max_side as f32 / size.width().max(size.height())).min(1.0);
    let (w, h) = (
        (size.width() * scale).ceil().clamp(1.0, max_side as f32) as u32,
        (size.height() * scale).ceil().clamp(1.0, max_side as f32) as u32,
    );
    let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or("the SVG has no size")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok(ColorImage::from_rgba_premultiplied(
        [w as usize, h as usize],
        pixmap.data(),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn resolves_relative_file_and_remote_destinations() {
        let base = Path::new("/notes");
        assert_eq!(
            resolve("img/a.png", Some(base)),
            Some(PathBuf::from("/notes/img/a.png"))
        );
        assert_eq!(
            resolve("/abs/b.png", Some(base)),
            Some(PathBuf::from("/abs/b.png"))
        );
        assert_eq!(
            resolve("file:///abs/c%20d.png", Some(base)),
            Some(PathBuf::from("/abs/c d.png"))
        );
        assert_eq!(resolve("https://example.com/x.png", Some(base)), None);
        assert_eq!(resolve("data:image/png;base64,AAAA", Some(base)), None);
        assert_eq!(resolve("DATA:image/png;base64,AAAA", Some(base)), None);
        assert_eq!(
            resolve("FILE:///abs/c%20d.png", Some(base)),
            Some(PathBuf::from("/abs/c d.png"))
        );
        // Short multibyte UTF-8 paths whose bytes cross indices 5 and 7
        // mid-character must not panic when checking `data:` / `file://`.
        assert_eq!(
            resolve("画像", Some(base)),
            Some(PathBuf::from("/notes/画像"))
        );
        assert_eq!(
            resolve("ab画像.png", Some(base)),
            Some(PathBuf::from("/notes/ab画像.png"))
        );
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("a%+5b"), "a%+5b");
    }

    fn wait_for(cache: &ImageCache, dest: &str, base: &Path) -> ImageSlot {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let slot = cache.get(dest, Some(base), 1);
            if !matches!(slot, ImageSlot::Loading) || Instant::now() > deadline {
                return slot;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_clone_is_the_same_cache() {
        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        let other = cache.clone();
        assert!(matches!(
            cache.get("note.png", Some(Path::new("/notes")), 1),
            ImageSlot::Loading
        ));
        assert_eq!(other.stored(), 1);
        // The worker may already have failed the missing file. Either way
        // the second view must not insert its own entry.
        assert!(matches!(
            other.get("note.png", Some(Path::new("/notes")), 1),
            ImageSlot::Loading | ImageSlot::Failed(_)
        ));
        assert_eq!(cache.stored(), 1);
    }

    #[test]
    fn loads_scales_and_reports_failures() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([255, 0, 0, 255]))
            .save(dir.path().join("small.png"))
            .unwrap();
        image::RgbaImage::new(MAX_DIMENSION * 2, 10)
            .save(dir.path().join("wide.png"))
            .unwrap();
        std::fs::write(dir.path().join("broken.png"), b"not a png").unwrap();

        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        match wait_for(&cache, "small.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(40.0, 20.0)),
            _ => panic!("small.png didn't load"),
        }
        let max_side = ctx
            .input(|i| i.max_texture_side)
            .min(MAX_DIMENSION as usize);
        match wait_for(&cache, "wide.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size.x, max_side as f32),
            _ => panic!("wide.png didn't load"),
        }
        assert!(matches!(
            wait_for(&cache, "broken.png", dir.path()),
            ImageSlot::Failed(_)
        ));
        assert!(matches!(
            wait_for(&cache, "missing.png", dir.path()),
            ImageSlot::Failed(_)
        ));
        assert!(matches!(
            cache.get("https://x/y.png", Some(dir.path()), 1),
            ImageSlot::Remote
        ));
    }

    #[test]
    fn svgs_render_at_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dot.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="20" height="20" fill="#ff0000"/></svg>"##,
        )
        .unwrap();
        let image = decode(&path, 4096).unwrap();
        assert_eq!(image.size, [40, 20]);
        assert_eq!(
            image.pixels[0],
            egui::Color32::from_rgb(255, 0, 0),
            "the rect is drawn"
        );
        assert_eq!(image.pixels[39].a(), 0, "the rest is transparent");
        // Scaled down to fit.
        assert_eq!(decode(&path, 10).unwrap().size, [10, 5]);
        // Not SVG at all.
        std::fs::write(&path, "<html>nope</html>").unwrap();
        assert!(decode(&path, 4096).unwrap_err().contains("SVG"));
    }

    #[test]
    fn an_svg_cant_pull_in_other_files() {
        // Review of #33: `<image href>` paths aren't read.
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.svg");
        std::fs::write(
            &other,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#00ff00"/></svg>"##,
        )
        .unwrap();
        let path = dir.path().join("outer.svg");
        for href in ["other.svg", &other.display().to_string(), "../other.svg"] {
            std::fs::write(
                &path,
                format!(
                    r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{href}"/></svg>"##
                ),
            )
            .unwrap();
            let image = decode(&path, 4096).unwrap();
            assert_eq!(image.pixels[0].a(), 0, "{href} was loaded");
        }
    }

    #[test]
    fn svgz_is_inflated() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dot.svgz");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="#0000ff"/></svg>"##,
        )
        .unwrap();
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        let image = decode(&path, 4096).unwrap();
        assert_eq!(image.pixels[0], egui::Color32::from_rgb(0, 0, 255));
    }

    fn save_png(path: &Path, w: u32, h: u32) {
        image::RgbaImage::from_pixel(w, h, image::Rgba([255, 0, 0, 255]))
            .save(path)
            .unwrap();
    }

    #[test]
    fn a_link_to_the_same_file_is_not_decoded_twice() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.png");
        save_png(&real, 4, 4);
        std::os::unix::fs::symlink("real.png", dir.path().join("alias.png")).unwrap();
        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.pause(true);
        cache.set_active(1);
        assert!(matches!(
            cache.get("real.png", Some(dir.path()), 1),
            ImageSlot::Loading
        ));
        assert!(matches!(
            cache.get("alias.png", Some(dir.path()), 1),
            ImageSlot::Loading
        ));
        assert_eq!(cache.stored(), 1);
        assert_eq!(cache.queued().len(), 1);
    }

    #[test]
    fn a_replaced_file_and_a_file_that_appears_are_decoded_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pic.png");
        save_png(&path, 40, 20);
        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.set_active(1);
        match wait_for(&cache, "pic.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(40.0, 20.0)),
            _ => panic!("pic.png didn't load"),
        }
        save_png(&path, 8, 8);
        cache.invalidate_stats();
        match wait_for(&cache, "pic.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(8.0, 8.0)),
            _ => panic!("the replaced file kept the old image"),
        }

        assert!(matches!(
            wait_for(&cache, "later.png", dir.path()),
            ImageSlot::Failed(_)
        ));
        save_png(&dir.path().join("later.png"), 4, 4);
        cache.invalidate_stats();
        match wait_for(&cache, "later.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(4.0, 4.0)),
            _ => panic!("a file that appeared stayed failed"),
        }
    }

    #[test]
    fn closing_a_tab_drops_its_image_and_a_full_cache_drops_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        save_png(&dir.path().join("a.png"), 40, 20);
        save_png(&dir.path().join("b.png"), 40, 20);
        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.set_active(1);
        // 40×20 is 3200 bytes. Two of them do not fit.
        cache.set_budget(4000);
        assert!(matches!(
            wait_for(&cache, "a.png", dir.path()),
            ImageSlot::Ready { .. }
        ));
        cache.release_user(1);
        assert_eq!(cache.stored(), 0, "closing the tab kept the texture");

        cache.set_active(1);
        assert!(matches!(
            wait_for(&cache, "a.png", dir.path()),
            ImageSlot::Ready { .. }
        ));
        assert!(matches!(
            wait_for(&cache, "b.png", dir.path()),
            ImageSlot::Ready { .. }
        ));
        assert_eq!(cache.stored(), 1, "the budget kept both textures");
        assert!(cache.resident_bytes() <= 4000);
        assert!(matches!(
            cache.get("b.png", Some(dir.path()), 1),
            ImageSlot::Ready { .. }
        ));
        assert!(
            !matches!(
                cache.get("a.png", Some(dir.path()), 1),
                ImageSlot::Ready { .. }
            ),
            "the image on screen was the one dropped"
        );
    }

    #[test]
    fn a_hidden_tab_does_not_stay_ahead_of_the_tab_on_screen() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.pause(true);
        cache.set_active(1);
        cache.get("a.png", Some(dir.path()), 1);
        cache.get("b.png", Some(dir.path()), 1);
        cache.set_active(2);
        cache.get("c.png", Some(dir.path()), 2);
        let queued = cache.queued();
        assert_eq!(queued.len(), 3);
        assert!(queued[0].ends_with("c.png"), "the tab on screen waited");
        cache.release_user(1);
        let queued = cache.queued();
        assert_eq!(queued.len(), 1);
        assert!(queued[0].ends_with("c.png"));
        assert_eq!(cache.stored(), 1);
    }

    #[test]
    fn modified_queued_image_updates_job_stamp_and_does_not_freeze() {
        // CRO-217: modifying an image while its decode job is still queued must
        // update the queued job's stamp instead of leaving it stuck in Loading.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pic.png");
        save_png(&path, 40, 20);

        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.pause(true);
        cache.set_active(1);

        assert!(matches!(
            cache.get("pic.png", Some(dir.path()), 1),
            ImageSlot::Loading
        ));
        assert_eq!(cache.queued().len(), 1);

        save_png(&path, 8, 8);
        cache.invalidate_stats();
        assert!(matches!(
            cache.get("pic.png", Some(dir.path()), 1),
            ImageSlot::Loading
        ));
        assert_eq!(cache.queued().len(), 1);

        cache.pause(false);
        match wait_for(&cache, "pic.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(8.0, 8.0)),
            other => panic!(
                "expected updated 8x8 Ready, got {:?}",
                matches!(other, ImageSlot::Loading)
            ),
        }
    }

    #[test]
    fn visible_images_exceeding_budget_do_not_thrash_eviction() {
        // CRO-218: visible images exceeding budget stay resident across the
        // one-frame grace window instead of thrashing; once one scrolls
        // off-screen and ages past the grace window, begin_frame() reclaims it
        // immediately without waiting for another decode.
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "b.png", "c.png"] {
            save_png(&dir.path().join(name), 40, 20);
        }
        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.set_active(1);
        // Each 40×20 RGBA texture is 3,200 bytes: 2 fit (6,400), 3 exceed (9,600).
        cache.set_budget(7_000);

        // Frame 1: load `a` and `b` so both have last_seen_frame == 1.
        cache.begin_frame();
        for name in ["a.png", "b.png"] {
            assert!(matches!(
                wait_for(&cache, name, dir.path()),
                ImageSlot::Ready { .. }
            ));
        }

        // Queue `c.png` while paused, then advance to Frame 2 BEFORE touching
        // `a` or `b`. Publishing `c.png` on Frame 2 must still keep `a` and `b`
        // resident via the one-frame grace window (1 + 1 >= 2).
        cache.pause(true);
        assert!(matches!(
            cache.get("c.png", Some(dir.path()), 1),
            ImageSlot::Loading
        ));
        cache.begin_frame();
        cache.pause(false);
        assert!(matches!(
            wait_for(&cache, "c.png", dir.path()),
            ImageSlot::Ready { .. }
        ));
        assert_eq!(
            cache.stored(),
            3,
            "one-frame grace must keep visible images from evicting each other"
        );
        assert_eq!(cache.resident_bytes(), 9_600);

        // Still on Frame 2: only `b` and `c` are painted (`a` scrolled off).
        assert!(matches!(
            cache.get("b.png", Some(dir.path()), 1),
            ImageSlot::Ready { .. }
        ));
        assert!(matches!(
            cache.get("c.png", Some(dir.path()), 1),
            ImageSlot::Ready { .. }
        ));

        // Frame 3: `a` aged out of the grace window (1 + 1 < 3), so
        // begin_frame() must reclaim it immediately without another decode.
        cache.begin_frame();
        assert_eq!(
            cache.stored(),
            2,
            "begin_frame() should reclaim off-screen entries past the grace window"
        );
        assert!(cache.resident_bytes() <= 7_000);
        assert!(matches!(
            cache.get("b.png", Some(dir.path()), 1),
            ImageSlot::Ready { .. }
        ));
        assert!(matches!(
            cache.get("c.png", Some(dir.path()), 1),
            ImageSlot::Ready { .. }
        ));
        assert!(
            !matches!(
                cache.get("a.png", Some(dir.path()), 1),
                ImageSlot::Ready { .. }
            ),
            "off-screen image should have been evicted"
        );
    }

    #[test]
    fn aliased_paths_do_not_roll_back_stamp_or_drop_users() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pic.png");
        save_png(&path, 40, 20);

        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.set_active(1);
        cache.set_stat_ttl(Duration::from_secs(60));

        // Tab 1 loads via `pic.png`; Tab 2 references the same file via `./pic.png`.
        match wait_for(&cache, "pic.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(40.0, 20.0)),
            _ => panic!("pic.png didn't load"),
        }
        match cache.get("./pic.png", Some(dir.path()), 2) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(40.0, 20.0)),
            _ => panic!("./pic.png should share the ready entry"),
        }

        // Replace the file and expire only `pic.png`'s TTL so `./pic.png`
        // keeps its older resolved entry.
        save_png(&path, 8, 8);
        cache.expire_resolved("pic.png", Some(dir.path()));
        match wait_for(&cache, "pic.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(8.0, 8.0)),
            _ => panic!("pic.png didn't refresh to 8x8"),
        }

        // Requesting the still-cached alias must see the newer 8x8 entry,
        // without rolling back the stamp or re-queuing.
        let calls_before = cache.identify_calls();
        match cache.get("./pic.png", Some(dir.path()), 2) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(8.0, 8.0)),
            _ => panic!("stale alias rolled back or re-queued the newer entry"),
        }
        assert_eq!(cache.identify_calls(), calls_before);

        // Tab 2's membership must have survived the stamp replacement when Tab 1 closes.
        cache.release_user(1);
        assert_eq!(
            cache.stored(),
            1,
            "stamp replacement must preserve other tabs in entry.users"
        );
        match cache.get("./pic.png", Some(dir.path()), 2) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(8.0, 8.0)),
            _ => panic!("Tab 2 lost its cached image when Tab 1 closed"),
        }
        cache.release_user(2);
        assert_eq!(cache.stored(), 0);
    }

    #[test]
    fn stat_ttl_caches_path_checks_and_refreshes_on_expiry() {
        // CRO-247: within STAT_TTL, get() serves from cache without re-stating;
        // once the TTL expires, a replacement on disk is noticed and re-decoded.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ttl.png");
        save_png(&path, 40, 20);

        let ctx = egui::Context::default();
        let cache = ImageCache::new(&ctx);
        cache.set_active(1);
        cache.set_stat_ttl(Duration::from_secs(60));

        match wait_for(&cache, "ttl.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(40.0, 20.0)),
            _ => panic!("ttl.png didn't load"),
        }
        let calls_after_load = cache.identify_calls();
        assert_eq!(
            calls_after_load, 1,
            "initial lookup should invoke identify() exactly once"
        );

        // Replace on disk: within the 60s TTL window, repeated get() calls
        // must skip identify() and keep serving cached Ready(40, 20).
        save_png(&path, 12, 12);
        for _ in 0..5 {
            match cache.get("ttl.png", Some(dir.path()), 1) {
                ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(40.0, 20.0)),
                _ => panic!("expected TTL cache hit before expiry"),
            }
        }
        assert_eq!(
            cache.identify_calls(),
            calls_after_load,
            "get() must not re-run identify() while the TTL is fresh"
        );

        // Expire TTL deterministically: the replacement is detected and decoded.
        cache.set_stat_ttl(Duration::ZERO);
        match wait_for(&cache, "ttl.png", dir.path()) {
            ImageSlot::Ready { size, .. } => assert_eq!(size, vec2(12.0, 12.0)),
            _ => panic!("expected updated 12x12 image after TTL expiry"),
        }
        assert!(cache.identify_calls() > calls_after_load);
    }

    #[test]
    fn decode_rejects_fifo_and_device_without_blocking() {
        // CRO-200: non-regular files (including through symlinks) must be
        // rejected as non-regular without blocking or reading device streams.
        let dir = tempfile::tempdir().unwrap();
        let fifo_png = dir.path().join("pipe.png");
        let fifo_svg = dir.path().join("pipe.svg");
        for fifo in [&fifo_png, &fifo_svg] {
            rustix::fs::mkfifoat(
                rustix::fs::CWD,
                fifo,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            )
            .unwrap();
        }
        let link_fifo = dir.path().join("link_fifo.png");
        let link_zero = dir.path().join("link_zero.png");
        std::os::unix::fs::symlink(&fifo_png, &link_fifo).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &link_zero).unwrap();

        for target in [
            fifo_png,
            fifo_svg,
            link_fifo,
            PathBuf::from("/dev/zero"),
            link_zero,
        ] {
            let label = target.display().to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(decode(&target, 4096));
            });
            let res = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("decode on non-regular file must return immediately");
            assert_eq!(
                res.unwrap_err(),
                "not a regular file",
                "expected regular-file check to reject {label}"
            );
        }
    }

    #[test]
    fn decode_rejects_raster_decompression_bombs_before_decoding() {
        // CRO-201: tiny BMP headers declaring huge dimensions or pixel counts
        // must be rejected by header inspection before allocating pixel buffers.
        fn bmp_header(w: i32, h: i32) -> Vec<u8> {
            let mut b = vec![0u8; 54];
            b[0] = b'B';
            b[1] = b'M';
            b[2..6].copy_from_slice(&54u32.to_le_bytes());
            b[10..14].copy_from_slice(&54u32.to_le_bytes());
            b[14..18].copy_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
            b[18..22].copy_from_slice(&w.to_le_bytes());
            b[22..26].copy_from_slice(&h.to_le_bytes());
            b[26..28].copy_from_slice(&1u16.to_le_bytes()); // planes
            b[28..30].copy_from_slice(&24u16.to_le_bytes()); // bpp
            b
        }

        let dir = tempfile::tempdir().unwrap();
        // Exceeds MAX_DECODE_DIMENSION (16,384) while using only 22,000 pixels
        // (~66 KB), which would pass default `image` memory limits on its own.
        let huge_side = dir.path().join("huge_side.bmp");
        fs::write(&huge_side, bmp_header(22_000, 1)).unwrap();
        let err = decode(&huge_side, 4096).unwrap_err();
        assert!(
            err.contains("exceed maximum") && err.contains(&MAX_DECODE_DIMENSION.to_string()),
            "expected MAX_DECODE_DIMENSION rejection for 22000x1, got: {err}"
        );

        // Within MAX_DECODE_DIMENSION and below image's default 512 MiB
        // max_alloc (100 MP × 3 Bpp = 300 MiB), but exceeds MAX_DECODE_PIXELS (32 MP).
        let huge_pixels = dir.path().join("huge_pixels.bmp");
        fs::write(&huge_pixels, bmp_header(10_000, 10_000)).unwrap();
        let err = decode(&huge_pixels, 4096).unwrap_err();
        assert!(
            err.contains("pixel count"),
            "expected MAX_DECODE_PIXELS rejection for 10000x10000, got: {err}"
        );
    }
}
