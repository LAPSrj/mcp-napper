use crate::sys;
use std::ffi::OsString;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Long enough for a program to finish replacing a file.
const MIN_DELAY: Duration = Duration::from_millis(200);
/// Every session sees a change at the same moment. A random part of this keeps
/// them from all starting a process at once.
const RANDOM_DELAY: Duration = Duration::from_millis(2000);

/// Notices when a watched folder gains or loses a file, or a watched file is written.
pub struct Watch {
    watcher: sys::Watcher,
    paths: Vec<PathBuf>,
    /// What the paths looked like when the manifest was last read.
    seen: Vec<Snapshot>,
    due: Option<Instant>,
}

#[derive(PartialEq)]
enum Snapshot {
    Missing,
    Folder(Vec<OsString>),
    File(Option<SystemTime>, u64),
}

impl Watch {
    pub fn new(watcher: sys::Watcher, paths: Vec<PathBuf>) -> Watch {
        let mut watch = Watch { watcher, paths, seen: Vec::new(), due: None };
        watch.seen = watch.look();
        watch
    }

    pub fn set_paths(&mut self, paths: &[PathBuf]) {
        if self.paths != paths {
            self.paths = paths.to_vec();
            self.seen = self.look();
        }
    }

    /// When the manifest should be read again, if something changed.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    pub fn on_wake(&mut self) {
        if !self.watcher.take_event() {
            return;
        }
        if self.look() == self.seen {
            self.due = None;
        } else if self.due.is_none() {
            let random = RandomState::new().build_hasher().finish() % RANDOM_DELAY.as_millis() as u64;
            self.due = Some(Instant::now() + MIN_DELAY + Duration::from_millis(random));
        }
    }

    /// Returns true if it's time to read the manifest again.
    pub fn take_due(&mut self) -> bool {
        if self.due.is_none_or(|d| d > Instant::now()) {
            return false;
        }
        self.due = None;
        let now = self.look();
        let changed = now != self.seen;
        self.seen = now;
        changed
    }

    /// Starts watching what exists now, and then looks at it, so that a change
    /// in between isn't missed.
    fn look(&mut self) -> Vec<Snapshot> {
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        for path in &self.paths {
            // A link's target can change without its own folder changing.
            for p in [Some(path.clone()), path.canonicalize().ok()].into_iter().flatten() {
                if p.is_dir() {
                    folders.push(p.clone());
                } else if p.is_file() {
                    files.push(p.clone());
                }
                // Also notices the path being created, replaced or deleted.
                folders.extend(p.ancestors().skip(1).find(|a| a.is_dir()).map(Path::to_path_buf));
            }
        }
        for list in [&mut folders, &mut files] {
            list.sort();
            list.dedup();
        }
        self.watcher.set(&folders, &files);
        self.paths.iter().map(|p| Snapshot::of(p)).collect()
    }
}

impl Snapshot {
    fn of(path: &Path) -> Snapshot {
        match path.metadata() {
            Ok(m) if m.is_dir() => {
                let entries = std::fs::read_dir(path).into_iter().flatten().flatten();
                let mut names: Vec<OsString> = entries.map(|e| e.file_name()).collect();
                names.sort();
                Snapshot::Folder(names)
            }
            Ok(m) => Snapshot::File(m.modified().ok(), m.len()),
            Err(_) => Snapshot::Missing,
        }
    }
}
