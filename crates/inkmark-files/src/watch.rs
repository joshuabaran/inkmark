//! inotify watches for the folders the tree currently has open. Collapsed
//! folders are not watched: a large tree would hit the kernel watch limit.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

pub struct Watch {
    watcher: RecommendedWatcher,
    rx: Receiver<Event>,
    dirs: HashSet<PathBuf>,
}

impl Watch {
    /// `wake` runs on the watch thread when something changes, so the UI can
    /// repaint without polling on a timer.
    pub fn new(wake: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let watcher = RecommendedWatcher::new(
            move |result: Result<Event, notify::Error>| {
                if let Ok(event) = result
                    && event_triggers_refresh(&event)
                {
                    let _ = tx.send(event);
                    wake();
                }
            },
            notify::Config::default(),
        )
        .map_err(std::io::Error::other)?;
        Ok(Self {
            watcher,
            rx,
            dirs: HashSet::new(),
        })
    }

    /// Watches exactly `dirs`, non-recursively. Extra watches are dropped and
    /// new ones added. A failure to watch one folder leaves the others alone
    /// and omits the failed directory from the tracked set so a later `sync`
    /// can retry it.
    pub fn sync(&mut self, dirs: &[PathBuf]) {
        let next: HashSet<PathBuf> = dirs.iter().cloned().collect();
        let removed: Vec<PathBuf> = self.dirs.difference(&next).cloned().collect();
        for dir in removed {
            let _ = self.watcher.unwatch(&dir);
            self.dirs.remove(&dir);
        }
        for dir in next {
            if self.dirs.contains(&dir) {
                continue;
            }
            if self
                .watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_ok()
            {
                self.dirs.insert(dir);
            }
        }
    }

    /// Watched directories that gained, lost or renamed an entry since the
    /// last call (or all watched directories if the OS watch queue overflowed
    /// and requested a rescan). Writes to a file's contents or metadata are
    /// ignored, so saving an open note does not list its folder again. The
    /// editor's atomic save still creates a temp file and renames it; that is
    /// a real directory change and is reported.
    pub fn changed(&mut self) -> Vec<PathBuf> {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            events.push(event);
        }
        collect_changed(&self.dirs, events)
    }
}

fn event_triggers_refresh(event: &Event) -> bool {
    directory_changed(event.kind) || event.need_rescan()
}

fn collect_changed(
    dirs: &HashSet<PathBuf>,
    events: impl IntoIterator<Item = Event>,
) -> Vec<PathBuf> {
    let mut out = HashSet::new();
    let mut rescan_all = false;
    for event in events {
        if event.need_rescan() {
            rescan_all = true;
            continue;
        }
        if !directory_changed(event.kind) {
            continue;
        }
        for path in &event.paths {
            if let Some(dir) = watched_dir(dirs, path) {
                out.insert(dir);
            }
        }
    }
    if rescan_all {
        return dirs.iter().cloned().collect();
    }
    out.into_iter().collect()
}

fn watched_dir(dirs: &HashSet<PathBuf>, path: &Path) -> Option<PathBuf> {
    if dirs.contains(path) {
        return Some(path.to_path_buf());
    }
    path.parent()
        .filter(|parent| dirs.contains(*parent))
        .map(Path::to_path_buf)
}

fn directory_changed(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    )
}

#[cfg(test)]
mod tests {
    use notify::event::{AccessKind, AccessMode, DataChange, Flag};

    use super::*;

    #[test]
    fn event_filter_ignores_reads_and_data_writes_but_keeps_rescan() {
        let read = Event::new(EventKind::Access(AccessKind::Open(AccessMode::Read)));
        assert!(!event_triggers_refresh(&read));

        let write = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)));
        assert!(!event_triggers_refresh(&write));

        let create = Event::new(EventKind::Create(notify::event::CreateKind::File));
        assert!(event_triggers_refresh(&create));

        let overflow = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(event_triggers_refresh(&overflow));
    }

    #[test]
    fn collect_changed_returns_all_watched_dirs_on_rescan() {
        let a = PathBuf::from("/tmp/a");
        let b = PathBuf::from("/tmp/b");
        let dirs: HashSet<PathBuf> = [a.clone(), b.clone()].into_iter().collect();
        let overflow = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        let mut changed = collect_changed(&dirs, [overflow]);
        changed.sort();
        assert_eq!(changed, vec![a, b]);
    }
}
