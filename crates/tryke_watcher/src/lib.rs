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
pub enum FileChangeBatch {
    Paths(Vec<PathBuf>),
    /// The OS dropped events, so any file may have changed.
    Rescan,
}

enum WatchEvent {
    Paths(Vec<PathBuf>),
    Rescan,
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
            let mut next = self.rx.recv().await;
            if next.is_none() {
                return Ok(None);
            }
            let mut paths = Vec::new();
            let mut rescan = false;
            while let Some(event) = next {
                match event {
                    WatchEvent::Paths(more) => paths.extend(more),
                    WatchEvent::Rescan => rescan = true,
                    WatchEvent::Error(error) => {
                        anyhow::bail!("filesystem watcher failed: {error}");
                    }
                }
                next = self.rx.try_recv().ok();
            }
            if rescan {
                // Files may have changed since their signatures were recorded.
                self.change_filter = ChangeFilter::default();
                return Ok(Some(FileChangeBatch::Rescan));
            }

            paths.sort();
            paths.dedup();
            let paths = self.change_filter.filter(&paths);
            if paths.is_empty() {
                debug!("File watcher: change batch had no meaningful changes");
                continue;
            }
            return Ok(Some(FileChangeBatch::Paths(paths)));
        }
    }

    /// Returns whether a rescan was among the discarded events.
    fn discard_pending(&mut self) -> bool {
        let mut rescan = false;
        while let Ok(event) = self.rx.try_recv() {
            rescan |= matches!(event, WatchEvent::Rescan);
            // The discarded change may have made recorded signatures stale.
            self.change_filter = ChangeFilter::default();
        }
        rescan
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
    is_skipped: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> Vec<PathBuf> {
    WalkBuilder::new(folder)
        .filter_entry(move |entry| !is_skipped(entry.path()))
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(DirEntry::into_path)
        .collect()
}

/// Watches a project for meaningful Python file changes.
///
/// This type owns the underlying OS watcher and normalizes its raw events into
/// coalesced, deduplicated batches suitable for async consumers.
pub struct FileWatcher {
    debouncer: Debouncer<RecommendedWatcher>,
    root: PathBuf,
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
        // An exclude can re-include a file inside an excluded folder, so skip
        // whole folders only when no pattern does that.
        let has_reincludes = gitignore.num_whitelists() > 0;
        let is_ignored = move |path: &Path| {
            gitignore
                .matched_path_or_any_parents(path, path.is_dir())
                .is_ignore()
        };
        let is_skipped_folder = {
            let is_ignored = is_ignored.clone();
            move |path: &Path| !has_reincludes && is_ignored(path)
        };
        let (tx, changes) = ChangeQueue::channel();
        // Opening a file or folder is not a change. Reporting it would rerun
        // tests when a worker imports a file, and listing a folder below would
        // trigger itself.
        let config = DebouncerConfig::default()
            .with_timeout(DEBOUNCE_DELAY)
            .with_notify_config(Config::default().with_event_kinds(EventKindMask::CORE));
        let debouncer = new_debouncer_opt(config, move |result: DebounceEventResult| {
            let event = match result {
                Ok(DebouncedEventBatch::Events(events)) => {
                    let mut paths = Vec::new();
                    for DebouncedEvent { path, .. } in events {
                        // Linux subscribes to a new folder only after it
                        // appears, so files saved straight into it produce no
                        // event of their own. Other platforms report them.
                        // Discovery does not follow linked folders.
                        if cfg!(target_os = "linux")
                            && path.is_dir()
                            && !path.is_symlink()
                            && !is_skipped_folder(&path)
                        {
                            paths.extend(files_in_folder(&path, is_skipped_folder.clone()));
                        }
                        paths.push(path);
                    }
                    WatchEvent::Paths(relevant_paths(paths, &is_ignored))
                }
                Ok(batch) => {
                    debug!("File watcher: some changes may have been missed: {batch:?}");
                    WatchEvent::Rescan
                }
                Err(error) => WatchEvent::Error(format!("{error:?}")),
            };
            let _ = tx.send(event);
        })?;
        let mut watcher = Self {
            debouncer,
            root: root.to_path_buf(),
            changes,
        };
        watcher.subscribe()?;
        Ok(watcher)
    }

    fn subscribe(&mut self) -> anyhow::Result<()> {
        self.debouncer
            .watcher()
            .watch(&self.root, notify::RecursiveMode::Recursive)?;
        Ok(())
    }

    /// Linux watches each folder separately, so a folder whose creation event
    /// was dropped stays unwatched until the root is subscribed again. Other
    /// platforms watch the whole tree.
    fn subscribe_to_missed_folders(&mut self) -> anyhow::Result<()> {
        if cfg!(target_os = "linux") {
            self.subscribe()?;
        }
        Ok(())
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
        let batch = self.changes.next_batch().await?;
        if batch == Some(FileChangeBatch::Rescan) {
            self.subscribe_to_missed_folders()?;
        }
        Ok(batch)
    }

    /// Discards batches that are already queued.
    ///
    /// # Errors
    /// Returns an error if missed folders cannot be subscribed to.
    pub fn discard_pending(&mut self) -> anyhow::Result<()> {
        if self.changes.discard_pending() {
            self.subscribe_to_missed_folders()?;
        }
        Ok(())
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

        assert_eq!(batch, FileChangeBatch::Paths(vec![edited]));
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
        assert_eq!(batch, FileChangeBatch::Paths(vec![path.clone()]));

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
        assert_eq!(batch, FileChangeBatch::Paths(vec![path]));
    }

    #[tokio::test]
    async fn deletion_is_reported_after_discarding_a_recreation() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("test_example.py");
        let (events, mut changes) = ChangeQueue::channel();
        let deleted = Some(FileChangeBatch::Paths(vec![path.clone()]));

        assert!(events.send(WatchEvent::Paths(vec![path.clone()])).is_ok());
        assert_eq!(changes.next_batch().await.expect("queue error"), deleted);

        fs::write(&path, "x = 1").expect("recreate");
        assert!(events.send(WatchEvent::Paths(vec![path.clone()])).is_ok());
        changes.discard_pending();

        fs::remove_file(&path).expect("delete");
        assert!(events.send(WatchEvent::Paths(vec![path])).is_ok());
        let batch = tokio::time::timeout(Duration::from_secs(1), changes.next_batch())
            .await
            .expect("deletion was not reported")
            .expect("queue error");
        assert_eq!(batch, deleted);
    }

    // Only Linux lists new folders.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn new_folders_report_the_files_a_full_scan_would_find() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().canonicalize().expect("canonicalize");
        let existing = root.join("existing");
        fs::create_dir(&existing).expect("create folder");
        fs::write(existing.join("test_old.py"), "").expect("write");
        let excludes = ["generated".to_owned(), "!generated/keep.py".to_owned()];
        let mut watcher = FileWatcher::spawn(&root, &excludes).expect("watch");

        std::os::unix::fs::symlink(&existing, root.join("linked")).expect("link");
        std::thread::sleep(DEBOUNCE_DELAY * 4);
        // Moving a filled folder into place reports only the folder.
        let staging = tempfile::tempdir_in(root.parent().expect("parent")).expect("tempdir");
        let generated = staging.path().join("generated");
        fs::create_dir(&generated).expect("create folder");
        fs::write(generated.join("keep.py"), "").expect("write");
        fs::write(generated.join("skipped.py"), "").expect("write");
        fs::rename(&generated, root.join("generated")).expect("move folder");

        let batch = tokio::time::timeout(Duration::from_secs(5), watcher.next_batch())
            .await
            .expect("no change reported")
            .expect("queue error");
        assert_eq!(
            batch,
            Some(FileChangeBatch::Paths(vec![root.join("generated/keep.py")]))
        );
    }

    // Only Linux can leave a folder unwatched after dropping events.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn rescan_restores_missing_subscriptions() {
        for discard in [false, true] {
            let directory = tempfile::tempdir().expect("tempdir");
            let root = directory.path().canonicalize().expect("canonicalize");
            let mut watcher = FileWatcher::spawn(&root, &[]).expect("watch");
            watcher.debouncer.watcher().unwatch(&root).expect("unwatch");

            let (events, queue) = ChangeQueue::channel();
            let changes = std::mem::replace(&mut watcher.changes, queue);
            assert!(events.send(WatchEvent::Rescan).is_ok());
            if discard {
                watcher.discard_pending().expect("discard");
            } else {
                let batch = watcher.next_batch().await.expect("queue error");
                assert_eq!(batch, Some(FileChangeBatch::Rescan));
            }
            watcher.changes = changes;

            let edited = root.join("edited.py");
            fs::write(&edited, "x = 1").expect("edit");
            let batch = tokio::time::timeout(Duration::from_secs(10), watcher.next_batch())
                .await
                .expect("no change reported")
                .expect("queue error");
            assert_eq!(batch, Some(FileChangeBatch::Paths(vec![edited])));
        }
    }

    #[tokio::test]
    async fn change_queue_reports_one_rescan_and_forgets_signatures() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("test_example.py");
        fs::write(&path, "x = 1").expect("write");
        let (events, mut changes) = ChangeQueue::channel();
        let paths = || WatchEvent::Paths(vec![path.clone()]);

        let mut batches = Vec::new();
        for queued in [
            vec![paths()],
            vec![paths(), WatchEvent::Rescan, paths(), WatchEvent::Rescan],
            vec![paths()],
        ] {
            for event in queued {
                assert!(events.send(event).is_ok());
            }
            batches.push(changes.next_batch().await.expect("queue error"));
        }

        assert_eq!(
            batches,
            [
                Some(FileChangeBatch::Paths(vec![path.clone()])),
                Some(FileChangeBatch::Rescan),
                Some(FileChangeBatch::Paths(vec![path.clone()])),
            ]
        );
    }
}
