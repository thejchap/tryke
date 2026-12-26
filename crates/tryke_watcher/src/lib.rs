use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use ignore::{DirEntry, WalkBuilder};
use log::debug;
use notify::RecommendedWatcher;
use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEvent, DebouncedEventBatch, Debouncer, new_debouncer,
};
use tokio::sync::mpsc;
use tryke_discovery::build_change_set_ignore;

const DEBOUNCE_DELAY: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
pub struct FileChangeBatch {
    pub paths: Vec<PathBuf>,
}

enum WatchEvent {
    Paths(Vec<PathBuf>),
    Error(String),
}

struct ChangeQueue {
    rx: mpsc::UnboundedReceiver<WatchEvent>,
    change_filter: ChangeFilter,
}

impl ChangeQueue {
    fn channel() -> (mpsc::UnboundedSender<WatchEvent>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            tx,
            Self {
                rx,
                change_filter: ChangeFilter::default(),
            },
        )
    }

    async fn next_batch(&mut self) -> anyhow::Result<Option<FileChangeBatch>> {
        loop {
            let Some(first) = self.rx.recv().await else {
                return Ok(None);
            };
            let mut paths = match first {
                WatchEvent::Paths(paths) => paths,
                WatchEvent::Error(error) => anyhow::bail!("filesystem watcher failed: {error}"),
            };

            while let Ok(event) = self.rx.try_recv() {
                match event {
                    WatchEvent::Paths(more) => paths.extend(more),
                    WatchEvent::Error(error) => {
                        anyhow::bail!("filesystem watcher failed: {error}");
                    }
                }
            }

            paths.sort();
            paths.dedup();
            let paths = self.change_filter.filter(&paths);
            if paths.is_empty() {
                debug!("File watcher: change batch had no meaningful changes");
                continue;
            }
            return Ok(Some(FileChangeBatch { paths }));
        }
    }

    fn discard_pending(&mut self) {
        while self.rx.try_recv().is_ok() {}
    }
}

fn relevant_paths(
    paths: impl IntoIterator<Item = PathBuf>,
    is_ignored: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "py"))
        .filter(|path| !is_ignored(path))
        .collect()
}

/// Finds files that were saved into a new folder before the OS watcher
/// subscribed to it, which produce no event of their own.
///
/// Known folders are not listed again: listing a folder opens it, which can
/// itself be reported as an event and would repeat forever. The creation time
/// distinguishes a folder that was deleted and recreated between two events.
struct KnownFolders(HashMap<PathBuf, Option<SystemTime>>);

impl KnownFolders {
    fn scan(root: &Path, is_ignored: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
        let folders = WalkBuilder::new(root)
            .standard_filters(false)
            .filter_entry(move |entry| entry.depth() == 0 || !is_ignored(entry.path()))
            .build()
            .filter_map(Result::ok)
            .filter(is_folder)
            .map(|entry| (entry.path().to_path_buf(), created(entry.path())))
            .collect();
        Self(folders)
    }

    /// If `path` is a folder not seen before, returns every file inside it
    /// that a full discovery scan would consider.
    fn files_in_new_folder(&mut self, path: &Path) -> Vec<PathBuf> {
        if !path.is_dir() {
            self.0.remove(path);
            return Vec::new();
        }
        if self
            .0
            .get(path)
            .is_some_and(|known| *known == created(path))
        {
            return Vec::new();
        }
        let mut files = Vec::new();
        for entry in WalkBuilder::new(path).build().filter_map(Result::ok) {
            if is_folder(&entry) {
                let created = created(entry.path());
                self.0.insert(entry.into_path(), created);
            } else {
                files.push(entry.into_path());
            }
        }
        files
    }
}

fn is_folder(entry: &DirEntry) -> bool {
    entry.file_type().is_some_and(|kind| kind.is_dir())
}

fn created(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.created().ok()
}

/// Watches a project for meaningful Python file changes.
///
/// This type owns the underlying OS watcher and normalizes its raw events into
/// coalesced, deduplicated batches suitable for async consumers.
pub struct FileWatcher {
    _debouncer: Debouncer<RecommendedWatcher>,
    changes: ChangeQueue,
}

impl FileWatcher {
    /// Starts a recursive watcher for Python files under `root`.
    ///
    /// # Errors
    /// Returns an error if the watcher cannot be created or subscribed to
    /// `root`.
    pub fn spawn(root: &Path, excludes: &[String]) -> anyhow::Result<Self> {
        let gitignore = build_change_set_ignore(root, excludes);
        let is_ignored = move |path: &Path| {
            gitignore
                .matched_path_or_any_parents(path, path.is_dir())
                .is_ignore()
        };
        let mut known_folders = KnownFolders::scan(root, is_ignored.clone());
        let (tx, changes) = ChangeQueue::channel();
        let mut debouncer = new_debouncer(DEBOUNCE_DELAY, move |result: DebounceEventResult| {
            let event = match result {
                Ok(DebouncedEventBatch::Events(events)) => {
                    let mut paths = Vec::new();
                    for DebouncedEvent { path, .. } in events {
                        if !is_ignored(&path) {
                            paths.extend(known_folders.files_in_new_folder(&path));
                            paths.push(path);
                        }
                    }
                    WatchEvent::Paths(relevant_paths(paths, &is_ignored))
                }
                // A rescan notice names no paths, so there is nothing to forward.
                Ok(batch) => {
                    debug!("File watcher: some changes may have been missed: {batch:?}");
                    return;
                }
                Err(error) => WatchEvent::Error(format!("{error:?}")),
            };
            let _ = tx.send(event);
        })?;
        debouncer
            .watcher()
            .watch(root, notify::RecursiveMode::Recursive)?;

        Ok(Self {
            _debouncer: debouncer,
            changes,
        })
    }

    /// Returns the next non-empty batch of meaningful file changes.
    ///
    /// Events already queued together are coalesced before content signatures
    /// are checked, preventing a single editor save from producing duplicate
    /// consumer work.
    ///
    /// # Errors
    /// Returns an error reported by the underlying filesystem watcher.
    pub async fn next_batch(&mut self) -> anyhow::Result<Option<FileChangeBatch>> {
        self.changes.next_batch().await
    }

    /// Discards batches that are already queued.
    pub fn discard_pending(&mut self) {
        self.changes.discard_pending();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSignature {
    mtime_nanos: i128,
    size: u64,
}

impl FileSignature {
    fn from_path(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?;
        let mtime_nanos = match modified.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX),
            Err(error) => -i128::try_from(error.duration().as_nanos()).unwrap_or(i128::MAX),
        };
        Some(Self {
            mtime_nanos,
            size: metadata.len(),
        })
    }
}

#[derive(Debug, Default)]
struct ChangeFilter {
    last_seen: HashMap<PathBuf, Option<FileSignature>>,
}

impl ChangeFilter {
    fn filter(&mut self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut changed = Vec::with_capacity(paths.len());
        for path in paths {
            let current = FileSignature::from_path(path);
            if self
                .last_seen
                .get(path)
                .is_none_or(|prior| *prior != current)
            {
                self.last_seen.insert(path.clone(), current);
                changed.push(path.clone());
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn change_filter_drops_unchanged_paths() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("test_example.py");
        fs::write(&path, "x = 1").expect("write");
        let mut filter = ChangeFilter::default();

        assert_eq!(
            filter.filter(std::slice::from_ref(&path)),
            vec![path.clone()]
        );
        assert!(filter.filter(&[path]).is_empty());
    }

    #[test]
    fn change_filter_reports_deletions() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("test_example.py");
        fs::write(&path, "x = 1").expect("write");
        let mut filter = ChangeFilter::default();
        let _ = filter.filter(std::slice::from_ref(&path));

        fs::remove_file(&path).expect("remove");

        assert_eq!(filter.filter(std::slice::from_ref(&path)), vec![path]);
    }

    #[test]
    fn change_filter_reports_content_changes() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("test_example.py");
        fs::write(&path, "x = 1").expect("write");
        let mut filter = ChangeFilter::default();
        let _ = filter.filter(std::slice::from_ref(&path));

        fs::write(&path, "x = 222").expect("update");

        assert_eq!(filter.filter(std::slice::from_ref(&path)), vec![path]);
    }

    #[test]
    fn change_filter_reports_first_observation_of_missing_path() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("deleted.py");
        let mut filter = ChangeFilter::default();

        assert_eq!(filter.filter(std::slice::from_ref(&path)), vec![path]);
    }

    #[test]
    fn relevant_paths_filters_non_python_and_ignored_files() {
        let directory = tempfile::tempdir().expect("tempdir");
        let python = directory.path().join("test_example.py");
        let ignored = directory.path().join("ignored.py");
        let text = directory.path().join("notes.txt");

        let paths = relevant_paths([python.clone(), ignored.clone(), text], |path| {
            path == ignored
        });

        assert_eq!(paths, vec![python]);
    }

    #[test]
    fn files_in_new_folder_lists_each_new_folder_once() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path();
        let existing = root.join("existing");
        fs::create_dir(&existing).expect("create existing folder");
        fs::write(existing.join("old.py"), "").expect("write");
        let mut folders = KnownFolders::scan(root, |_| false);
        assert!(folders.files_in_new_folder(&existing).is_empty());

        let package = root.join("package");
        let nested = package.join("nested");
        let module = nested.join("module.py");
        fs::create_dir_all(&nested).expect("create package");
        fs::write(&module, "").expect("write");
        assert_eq!(
            folders.files_in_new_folder(&package),
            std::slice::from_ref(&module)
        );
        assert!(folders.files_in_new_folder(&package).is_empty());
        assert!(folders.files_in_new_folder(&nested).is_empty());

        fs::remove_dir_all(&package).expect("remove package");
        assert!(folders.files_in_new_folder(&package).is_empty());
        fs::create_dir_all(&nested).expect("recreate package");
        fs::write(&module, "").expect("write");
        assert_eq!(folders.files_in_new_folder(&package), [module]);
    }

    #[tokio::test]
    async fn change_queue_coalesces_manually_triggered_events() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("test_example.py");
        fs::write(&path, "x = 1").expect("write");
        let (events, mut changes) = ChangeQueue::channel();

        events
            .send(WatchEvent::Paths(vec![path.clone(), path.clone()]))
            .expect("send initial event");
        let batch = changes
            .next_batch()
            .await
            .expect("queue error")
            .expect("queue closed");
        assert_eq!(batch.paths, vec![path.clone()]);

        fs::write(&path, "x = 222").expect("update");
        events
            .send(WatchEvent::Paths(Vec::new()))
            .expect("send empty event");
        events
            .send(WatchEvent::Paths(vec![path.clone()]))
            .expect("send changed event");
        let batch = changes
            .next_batch()
            .await
            .expect("queue error")
            .expect("queue closed");
        assert_eq!(batch.paths, vec![path]);
    }
}
