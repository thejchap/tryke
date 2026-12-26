use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use ignore::{DirEntry, WalkBuilder};
use log::debug;
use notify::{Config, EventKindMask, RecommendedWatcher};
use notify_debouncer_mini::{
    Config as DebouncerConfig, DebounceEventResult, DebouncedEvent, DebouncedEventBatch, Debouncer,
    new_debouncer_opt,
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

/// Returns every file under `folder` that a full discovery scan would consider.
fn files_in_folder(
    folder: &Path,
    is_ignored: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> Vec<PathBuf> {
    WalkBuilder::new(folder)
        .filter_entry(move |entry| !is_ignored(entry.path()))
        .build()
        .filter_map(Result::ok)
        .map(DirEntry::into_path)
        .filter(|path| path.is_file())
        .collect()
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
        let gitignore = Arc::new(build_change_set_ignore(root, excludes));
        let is_ignored = move |path: &Path| {
            gitignore
                .matched_path_or_any_parents(path, path.is_dir())
                .is_ignore()
        };
        let (tx, changes) = ChangeQueue::channel();
        // Opening a file or folder is not a change. Reporting it would rerun
        // tests when a worker imports a file, and listing a folder below would
        // trigger itself.
        let config = DebouncerConfig::default()
            .with_timeout(DEBOUNCE_DELAY)
            .with_notify_config(Config::default().with_event_kinds(EventKindMask::CORE));
        let mut debouncer = new_debouncer_opt(config, move |result: DebounceEventResult| {
            let event = match result {
                Ok(DebouncedEventBatch::Events(events)) => {
                    let mut paths = Vec::new();
                    for DebouncedEvent { path, .. } in events {
                        // Linux subscribes to a new folder only after it
                        // appears, so files saved straight into it produce no
                        // event of their own. Other platforms report them.
                        if cfg!(target_os = "linux") && path.is_dir() && !is_ignored(&path) {
                            paths.extend(files_in_folder(&path, is_ignored.clone()));
                        }
                        paths.push(path);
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
    fn files_in_folder_lists_nested_files_and_skips_ignored_folders() {
        let directory = tempfile::tempdir().expect("tempdir");
        let package = directory.path().join("package");
        let module = package.join("nested/module.py");
        let ignored = package.join("ignored/skipped.py");
        for file in [&module, &ignored] {
            fs::create_dir_all(file.parent().expect("parent")).expect("create folder");
            fs::write(file, "").expect("write");
        }

        let files = files_in_folder(&package, |path| path.ends_with("ignored"));

        assert_eq!(files, [module]);
    }

    // Only Linux reports files being opened.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn watcher_reports_edits_but_not_reads() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().canonicalize().expect("canonicalize");
        let read = root.join("read.py");
        let edited = root.join("edited.py");
        fs::write(&read, "x = 1").expect("write");
        let mut watcher = FileWatcher::spawn(&root, &[]).expect("watch");

        let _ = fs::read(&read).expect("read");
        std::thread::sleep(DEBOUNCE_DELAY * 4);
        fs::write(&edited, "x = 1").expect("edit");
        let batch = tokio::time::timeout(Duration::from_secs(10), watcher.next_batch())
            .await
            .expect("no change reported")
            .expect("queue error")
            .expect("queue closed");

        assert_eq!(batch.paths, [edited]);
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
