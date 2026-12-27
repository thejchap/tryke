use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use ignore::gitignore::Gitignore;
use log::{debug, trace, warn};
use rayon::prelude::*;
use salsa::Setter;
use tryke_config::Project;
use tryke_types::{HookItem, TestItem};

use super::{
    cache::{DiskCache, FileKey},
    db::{Database, DiscoveredFile, SourceFile, discover_file},
    import_graph::{GraphEntry, ImportGraph},
};

pub struct Discoverer {
    db: Database,
    inputs: HashMap<PathBuf, SourceFile>,
    root: PathBuf,

    /// Absolute source roots used to resolve `from foo.bar import x`
    /// against the enumerated project files. Derived from
    /// `[tool.tryke] src` joined onto `root` and canonicalized. Defaults
    /// to `[root]` (project root) when the config doesn't set `src`.
    src_roots: Vec<PathBuf>,
    import_graph: ImportGraph,
    excludes: Vec<String>,

    /// Set of all project-local python files known to the discoverer.
    /// Populated by the most recent `rediscover` and updated by
    /// `rediscover_changed` so import candidates can be resolved via
    /// `HashSet` membership instead of per-import `stat()` syscalls.
    project_files: HashSet<PathBuf>,

    /// Authoritative store of per-file discovery results. Populated by
    /// the most recent `rediscover` / `rediscover_changed` from either
    /// a disk-cache hit or a salsa parse. Reader methods (`tests`,
    /// `hooks`, `testing_guard_else_locations`) read from here so
    /// cached files are visible without a salsa parse.
    results: HashMap<PathBuf, DiscoveredFile>,

    /// Persistent mtime/size-keyed cache of `DiscoveredFile` results,
    /// loaded at construction and saved after each `rediscover`.
    cache: DiskCache,

    /// The `FileKey` (mtime + size) observed during the most recent
    /// stat of each enumerated file. Used to decide which entries to
    /// persist back into `cache` after parsing.
    cache_keys_hit: HashMap<PathBuf, FileKey>,

    /// Files that `apply_changes` found through a reported folder, with the
    /// `FileKey` from before they were read. The file's own event may arrive
    /// later and must not count as another change.
    found_in_folders: HashMap<PathBuf, FileKey>,
}

#[derive(Debug, Default)]
pub struct ChangeImpact {
    pub paths: Vec<PathBuf>,
    pub affected_modules: Vec<String>,
    pub affected_tests: Vec<TestItem>,
}

/// Result of the parallel stat-and-maybe-read phase of `rediscover`.
enum FileWork {
    Hit {
        path: PathBuf,
        data: DiscoveredFile,
        key: FileKey,
    },
    Miss {
        path: PathBuf,
        source: String,
        key: FileKey,
    },
    StatError {
        path: PathBuf,
    },
}

impl Discoverer {
    /// Create a discoverer from resolved project settings.
    #[must_use]
    pub fn new(project: &Project) -> Self {
        Self::from_parts(
            project.root(),
            project.src_roots(),
            &project.discovery().exclude,
            project.cache_dir(),
        )
    }

    /// Creates a discoverer with caller-provided roots, excludes, and cache location.
    ///
    /// `cache_dir` must already reflect CLI/config precedence. `None` selects
    /// the default `<project-root>/.tryke/cache` location.
    #[must_use]
    pub fn from_parts(
        root: &Path,
        src_roots: Vec<PathBuf>,
        excludes: &[String],
        cache_dir: Option<&Path>,
    ) -> Self {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let src_roots = src_roots
            .into_iter()
            .map(|src_root| src_root.canonicalize().unwrap_or(src_root))
            .collect();

        let cache = cache_dir.map_or_else(
            || DiskCache::load_in_state_dir(root.join(".tryke")),
            |dir| DiskCache::load_in_dir(dir.to_path_buf()),
        );

        Self {
            db: Database::default(),
            inputs: HashMap::new(),
            root,
            src_roots,
            import_graph: ImportGraph::default(),
            excludes: excludes.to_vec(),
            project_files: HashSet::new(),
            results: HashMap::new(),
            cache,
            cache_keys_hit: HashMap::new(),
            found_in_folders: HashMap::new(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Load the persistent scheduling history stored beside this
    /// discoverer's cache, keyed to its root.
    #[must_use]
    pub fn load_scheduling_history(&self) -> super::SchedulingHistory {
        self.cache.load_scheduling_history(&self.root)
    }

    #[must_use]
    pub fn excludes(&self) -> &[String] {
        &self.excludes
    }

    pub fn rediscover(&mut self) -> Vec<TestItem> {
        let mut paths = super::collect_python_files(&self.root, &self.excludes);
        paths.sort();
        debug!(
            "Rediscover: found {} Python files in {}",
            paths.len(),
            self.root.display()
        );
        let path_set: HashSet<PathBuf> = paths.iter().cloned().collect();

        // Phase 1: in parallel, stat every file and consult the disk
        // cache. For cache hits we keep the cached `DiscoveredFile`;
        // for misses we also carry the file text (read opportunistically
        // during stat) so the parallel parse phase doesn't have to read
        // it again. The closure captures `&self.cache` only — the
        // rest of `self` holds a salsa `Database` that isn't `Sync`.
        let cache_ref = &self.cache;
        let keyed: Vec<FileWork> = paths
            .par_iter()
            .map(|path| Self::prepare_work(cache_ref, path))
            .collect();

        // Phase 2: drop cache entries for paths we no longer enumerate
        // (file deleted or newly excluded).
        self.cache.retain(&path_set);

        // Phase 3: serial ingest of cache hits + upsert misses into
        // salsa. Salsa mutations require `&mut self.db`, so this runs
        // single-threaded. The expensive work has already happened.
        let mut misses: Vec<PathBuf> = Vec::new();
        let mut hit_count = 0usize;
        let removed: Vec<PathBuf> = self
            .results
            .keys()
            .filter(|p| !path_set.contains(*p))
            .cloned()
            .collect();
        for path in removed {
            self.import_graph.remove(&path);
            self.inputs.remove(&path);
            self.results.remove(&path);
        }
        for work in keyed {
            match work {
                FileWork::Hit { path, data, key } => {
                    // Hot path: file unchanged since last run. Use the
                    // cached result directly; no parse, no salsa.
                    self.results.insert(path.clone(), data);
                    self.cache_keys_hit
                        .entry(path)
                        .and_modify(|k| *k = key)
                        .or_insert(key);
                    hit_count += 1;
                }
                FileWork::Miss { path, source, key } => {
                    self.upsert_source(&path, source);
                    self.cache_keys_hit.insert(path.clone(), key);
                    misses.push(path);
                }
                FileWork::StatError { path } => {
                    warn!("rediscover: stat failed for {}, skipping", path.display());
                }
            }
        }
        debug!(
            "Rediscover: cache hits {}/{} ({} parses pending)",
            hit_count,
            paths.len(),
            misses.len()
        );

        // Phase 4: parallel parse for all misses. Salsa's memo tables
        // absorb concurrent queries via the cloned `StorageHandle`.
        let miss_snapshots: Vec<(PathBuf, SourceFile)> = misses
            .iter()
            .filter_map(|p| self.inputs.get(p).map(|f| (p.clone(), *f)))
            .collect();
        let miss_results: Vec<(PathBuf, DiscoveredFile)> = self.parse_in_parallel(&miss_snapshots);
        for (path, data) in &miss_results {
            self.results.insert(path.clone(), data.clone());
            if let Some(&key) = self.cache_keys_hit.get(path) {
                self.cache.insert(path.clone(), key, data.clone());
            }
        }

        // Phase 5: resolve import candidates for every file (hit + miss)
        // against the enumerated file set, then update the import
        // graph and collect tests. Resolution is parallel — per-file
        // work is independent and fast HashSet lookups still accrue.
        let resolved: Vec<(PathBuf, Vec<PathBuf>, bool, Vec<TestItem>)> = self
            .results
            .par_iter()
            .map(|(path, result)| {
                let imports =
                    crate::resolve_import_candidate_groups(&result.import_candidates, &path_set);
                (
                    path.clone(),
                    imports,
                    result.dynamic_imports,
                    result.parsed.tests.clone(),
                )
            })
            .collect();
        let mut tests: Vec<TestItem> = Vec::new();
        for (path, imports, dynamic, file_tests) in resolved {
            self.import_graph.update(path.clone(), imports);
            if dynamic {
                self.import_graph.mark_always_dirty(path);
            } else {
                self.import_graph.clear_always_dirty(&path);
            }
            tests.extend(file_tests);
        }
        self.project_files = path_set;

        // Phase 6: persist the cache. Save errors are logged but not
        // propagated — a stale cache is annoying, but a failed save
        // shouldn't fail discovery.
        if let Err(err) = self.cache.save() {
            warn!("rediscover: failed to save discovery cache: {err}");
        }

        super::sort_tests(&mut tests);
        debug!("Rediscover: discovered {} tests total", tests.len());
        tests
    }

    /// Discover tests within the given `walk_roots` only. Used for the
    /// `tryke test path/...` fast path: skips the full-project walk and
    /// the import-graph build (phase 5), since path-restricted runs
    /// don't drive change-based selection.
    ///
    /// Resets `results`, `inputs`, and the import graph (incl.
    /// `always_dirty`) up front so this method's "subset only" semantics
    /// hold even if the `Discoverer` is accidentally reused across calls.
    /// The long-lived `Discoverer` used by server/watch must not call
    /// this method — skipping import-graph maintenance would corrupt
    /// their incremental state.
    pub fn rediscover_restricted(&mut self, walk_roots: &[PathBuf]) -> Vec<TestItem> {
        // Defensive reset: if a non-fresh Discoverer reaches this method,
        // stale entries here would leak into `tests()` / `hooks()` and
        // `always_dirty` lookups for files outside `walk_roots`.
        self.results.clear();
        self.inputs.clear();
        self.import_graph = ImportGraph::default();

        let paths = super::collect_python_files_restricted(&self.root, walk_roots, &self.excludes);
        debug!(
            "Rediscover_restricted: found {} Python files across {} walk roots",
            paths.len(),
            walk_roots.len()
        );
        let path_set: HashSet<PathBuf> = paths.iter().cloned().collect();

        // Phase 1: parallel stat + cache lookup (same as `rediscover`).
        let cache_ref = &self.cache;
        let keyed: Vec<FileWork> = paths
            .par_iter()
            .map(|path| Self::prepare_work(cache_ref, path))
            .collect();

        // Phase 2 (`self.cache.retain`) intentionally skipped: we walked
        // a deliberate subset, so we must not evict entries for files
        // outside the walk roots — they're still valid for the next
        // full `rediscover`.

        // Phase 3: serial salsa ingest.
        let mut misses: Vec<PathBuf> = Vec::new();
        let mut hit_count = 0usize;
        for work in keyed {
            match work {
                FileWork::Hit { path, data, key } => {
                    self.results.insert(path.clone(), data);
                    self.cache_keys_hit
                        .entry(path)
                        .and_modify(|k| *k = key)
                        .or_insert(key);
                    hit_count += 1;
                }
                FileWork::Miss { path, source, key } => {
                    self.upsert_source(&path, source);
                    self.cache_keys_hit.insert(path.clone(), key);
                    misses.push(path);
                }
                FileWork::StatError { path } => {
                    warn!(
                        "rediscover_restricted: stat failed for {}, skipping",
                        path.display()
                    );
                }
            }
        }
        debug!(
            "Rediscover_restricted: cache hits {}/{} ({} parses pending)",
            hit_count,
            paths.len(),
            misses.len()
        );

        // Phase 4: parallel parse for misses.
        let miss_snapshots: Vec<(PathBuf, SourceFile)> = misses
            .iter()
            .filter_map(|p| self.inputs.get(p).map(|f| (p.clone(), *f)))
            .collect();
        let miss_results: Vec<(PathBuf, DiscoveredFile)> = self.parse_in_parallel(&miss_snapshots);
        for (path, data) in &miss_results {
            self.results.insert(path.clone(), data.clone());
            if let Some(&key) = self.cache_keys_hit.get(path) {
                self.cache.insert(path.clone(), key, data.clone());
            }
        }

        // Phase 5 (full import-graph rebuild) intentionally skipped:
        // restricted discovery doesn't drive change-based selection, so
        // the import edges aren't consulted. We do a lightweight pass to
        // mark always-dirty files so dynamic-import warnings still
        // surface for the discovered subset.
        let dynamic_paths: Vec<PathBuf> = path_set
            .iter()
            .filter(|p| self.results.get(*p).is_some_and(|r| r.dynamic_imports))
            .cloned()
            .collect();
        for path in dynamic_paths {
            self.import_graph.mark_always_dirty(path);
        }

        self.project_files.clone_from(&path_set);

        // Phase 6: persist cache.
        if let Err(err) = self.cache.save() {
            warn!("rediscover_restricted: failed to save discovery cache: {err}");
        }

        // Collect tests only from the restricted set so the return is
        // independent of any prior state on `self.results`. Iterate the
        // sorted `paths` Vec (not the HashSet) so the output order is
        // deterministic across runs.
        let mut tests: Vec<TestItem> = paths
            .iter()
            .filter_map(|p| self.results.get(p))
            .flat_map(|r| r.parsed.tests.clone())
            .collect();
        super::sort_tests(&mut tests);
        debug!(
            "Rediscover_restricted: discovered {} tests total",
            tests.len()
        );
        tests
    }

    /// Stat `path` and consult the disk cache. On a cache hit, return
    /// the cached `DiscoveredFile` without reading the file. On a
    /// miss, read the file text so the parse phase doesn't stat-then-
    /// read (halving the syscalls per miss).
    ///
    /// Takes `&DiskCache` rather than `&self` so rayon workers can
    /// share it across threads — `Discoverer` holds a salsa
    /// `Database` that isn't `Sync`.
    fn prepare_work(cache: &DiskCache, path: &Path) -> FileWork {
        let Ok(metadata) = std::fs::metadata(path) else {
            return FileWork::StatError {
                path: path.to_path_buf(),
            };
        };
        let Ok(key) = FileKey::from_metadata(&metadata) else {
            return FileWork::StatError {
                path: path.to_path_buf(),
            };
        };
        if let Some(data) = cache.get(path, &key) {
            FileWork::Hit {
                path: path.to_path_buf(),
                data: data.clone(),
                key,
            }
        } else {
            let source = std::fs::read_to_string(path).unwrap_or_default();
            FileWork::Miss {
                path: path.to_path_buf(),
                source,
                key,
            }
        }
    }

    /// Run `discover_file` across many salsa `SourceFile` inputs in parallel.
    /// Each rayon worker materialises its own `Database` from a `Sync`
    /// `StorageHandle`; the underlying salsa memo tables are shared via Arc,
    /// so parses populate one cache.
    fn parse_in_parallel(
        &self,
        snapshots: &[(PathBuf, SourceFile)],
    ) -> Vec<(PathBuf, DiscoveredFile)> {
        let handle = self.db.storage_handle();
        snapshots
            .par_iter()
            .map_init(
                || Database::from_handle(handle.clone()),
                |db, (path, file)| (path.clone(), discover_file(db, *file)),
            )
            .collect()
    }

    /// Upsert the salsa input for `path` with the given text: either create
    /// a new `SourceFile` or call `set_text` on the existing one if changed.
    fn upsert_source(&mut self, path: &Path, text: String) {
        if let Some(file) = self.inputs.get(path) {
            if file.text(&self.db) != &text {
                trace!("Rediscover: re-parsing changed file {}", path.display());
                file.set_text(&mut self.db).to(text);
            }
        } else {
            trace!("Rediscover: parsing new file {}", path.display());
            let file = SourceFile::new(
                &self.db,
                text,
                self.root.clone(),
                self.src_roots.clone(),
                path.to_path_buf(),
            );
            self.inputs.insert(path.to_path_buf(), file);
        }
    }

    pub fn tests(&self) -> Vec<TestItem> {
        let mut tests: Vec<TestItem> = self
            .results
            .values()
            .flat_map(|r| r.parsed.tests.clone())
            .collect();
        super::sort_tests(&mut tests);
        tests
    }

    /// Returns all hooks discovered across all known files.
    pub fn hooks(&self) -> Vec<HookItem> {
        self.results
            .values()
            .flat_map(|r| r.parsed.hooks.clone())
            .collect()
    }

    /// Drop paths that don't fall under the project root.
    ///
    /// Used by callers that take untrusted input (notably the server's
    /// `did_change` RPC handler, where a local process could otherwise
    /// pass `/etc/passwd` and pollute the import graph by getting
    /// `path_to_module` to return an empty string and `rediscover_changed`
    /// to slurp arbitrary disk content). Canonicalises both sides so
    /// macOS's `/var → /private/var` symlink and similar cases compare
    /// correctly.
    pub fn filter_in_root(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let canonical_root = Self::canonicalize_path(&self.root);
        Self::canonicalize_paths(paths)
            .into_iter()
            .filter(|p| p.starts_with(&canonical_root))
            .collect()
    }

    /// `true` if `path` is excluded from discovery by the project's
    /// `.gitignore`, `.ignore`, or `[tool.tryke] exclude` rules — the
    /// same layered matcher the FS watcher uses to decide which file
    /// changes to act on.
    ///
    /// Builds the matcher per call. That's intentional: discovery
    /// callers invoke this at most a handful of times per save
    /// (`apply_change` calls it once per change set), so the per-call
    /// build is negligible and keeps construction free of `OnceCell`
    /// / `Arc` machinery. If a hot path ever needs many calls, cache
    /// at the caller.
    #[must_use]
    pub fn is_excluded(&self, path: &Path) -> bool {
        super::build_change_set_ignore(&self.root, &self.excludes)
            .matched_path_or_any_parents(path, false)
            .is_ignore()
    }

    /// Applies eligible project-local Python changes and returns their impact.
    ///
    /// A folder also stands for the files that are gone from it, new in it or
    /// changed, because moving or replacing a folder reports only the folder.
    pub fn apply_changes(&mut self, paths: &[PathBuf]) -> ChangeImpact {
        let ignore = super::build_change_set_ignore(&self.root, &self.excludes);
        let mut paths: BTreeSet<PathBuf> = self.filter_in_root(paths).into_iter().collect();
        paths.retain(|path| !self.was_found_in_folder(path));
        let gone = self.files_gone_from_folders(&paths);
        let changed = self.files_changed_in_folders(&paths, &ignore);
        paths.extend(gone);
        paths.extend(changed.iter().map(|(path, _)| path.clone()));
        self.found_in_folders.extend(changed);
        let paths = paths
            .into_iter()
            .filter(|path| path.extension().is_some_and(|extension| extension == "py"))
            .filter(|path| !ignore.matched_path_or_any_parents(path, false).is_ignore())
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return ChangeImpact::default();
        }

        // A deleted or shadowed file loses its importers during the update, so
        // collect them from the old graph as well as the new one.
        let mut affected_files = self.affected_files(&paths);
        self.rediscover_changed(&paths);
        affected_files.extend(self.affected_files(&paths));
        let affected_modules = self.modules_in(&affected_files);
        let affected_tests = self.tests_in(&affected_files);
        ChangeImpact {
            paths,
            affected_modules,
            affected_tests,
        }
    }

    /// Checks each known file once, so that deleting many files together stays
    /// fast.
    fn files_gone_from_folders(&self, paths: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
        let folders: HashSet<&Path> = paths
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| !path.is_file())
            .collect();
        if folders.is_empty() {
            return Vec::new();
        }
        self.project_files
            .iter()
            .filter(|file| file.ancestors().any(|path| folders.contains(path)) && !file.exists())
            .cloned()
            .collect()
    }

    /// Skips files that match the last scan: Windows reports a folder whenever
    /// a file in it changes, and that must not rerun tests for its neighbors.
    fn files_changed_in_folders(
        &self,
        paths: &BTreeSet<PathBuf>,
        ignore: &Gitignore,
    ) -> Vec<(PathBuf, FileKey)> {
        let folders = paths.iter().filter(|path| path.is_dir()).cloned().collect();
        super::files_in_folders(&self.root, folders, ignore)
            .into_iter()
            .filter(|path| path.extension().is_some_and(|extension| extension == "py"))
            .filter_map(|path| {
                let key = FileKey::from_path(&path).ok()?;
                self.cache.get(&path, &key).is_none().then_some((path, key))
            })
            .collect()
    }

    /// Returns whether `path` is unchanged since it was found through a folder.
    /// The cache forgets deleted files, so one that returns counts as changed.
    fn was_found_in_folder(&self, path: &Path) -> bool {
        self.found_in_folders.get(path).is_some_and(|found| {
            self.cache.get(path, found).is_some()
                && FileKey::from_path(path).is_ok_and(|key| key == *found)
        })
    }

    pub fn rediscover_changed(&mut self, changed: &[PathBuf]) -> Vec<TestItem> {
        let changed = Self::canonicalize_paths(changed);
        debug!(
            "Rediscover_changed: processing {} changed paths",
            changed.len()
        );
        let mut touched: Vec<PathBuf> = Vec::new();
        let mut project_files_changed = false;
        for path in &changed {
            if path.extension().is_some_and(|ext| ext == "py") {
                if path.exists() {
                    let text = std::fs::read_to_string(path).unwrap_or_default();
                    self.upsert_source(path, text);
                    project_files_changed |= self.project_files.insert(path.clone());
                    touched.push(path.clone());
                } else {
                    trace!(
                        "Rediscover_changed: removing deleted file {}",
                        path.display()
                    );
                    self.import_graph.remove(path);
                    self.inputs.remove(path);
                    project_files_changed |= self.project_files.remove(path);
                    self.results.remove(path);
                    self.cache.remove(path);
                }
            }
        }
        for path in &touched {
            if let Some(file) = self.inputs.get(path).copied() {
                let result = discover_file(&self.db, file);
                if result.dynamic_imports {
                    self.import_graph.mark_always_dirty(path.clone());
                } else {
                    self.import_graph.clear_always_dirty(path);
                }
                // Update both the in-memory result set and the disk
                // cache so the new parse sticks for this file.
                if let Ok(key) = FileKey::from_path(path) {
                    self.cache.insert(path.clone(), key, result.clone());
                }
                self.results.insert(path.clone(), result);
            }
        }
        // Adding or removing a file can change what imports in unchanged files
        // resolve to, so relink every file in that case.
        let relink: Vec<&PathBuf> = if project_files_changed {
            self.results.keys().collect()
        } else {
            touched.iter().collect()
        };
        for path in relink {
            if let Some(result) = self.results.get(path) {
                let imports = crate::resolve_import_candidate_groups(
                    &result.import_candidates,
                    &self.project_files,
                );
                self.import_graph.update(path.clone(), imports);
            }
        }
        if let Err(err) = self.cache.save() {
            warn!("rediscover_changed: failed to save discovery cache: {err}");
        }
        let mut tests: Vec<TestItem> = self
            .results
            .values()
            .flat_map(|r| r.parsed.tests.clone())
            .collect();
        super::sort_tests(&mut tests);
        debug!("Rediscover_changed: {} tests after update", tests.len());
        tests
    }

    fn canonicalize_path(p: &Path) -> PathBuf {
        if let Ok(c) = p.canonicalize() {
            return c;
        }
        // File may be deleted; canonicalize parent + filename
        if let (Some(parent), Some(name)) = (p.parent(), p.file_name())
            && let Ok(cp) = parent.canonicalize()
        {
            return cp.join(name);
        }
        p.to_path_buf()
    }

    fn canonicalize_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
        paths.iter().map(|p| Self::canonicalize_path(p)).collect()
    }

    /// Returns all files transitively affected by the given changed paths.
    pub fn affected_files(&self, changed: &[PathBuf]) -> HashSet<PathBuf> {
        let changed = Self::canonicalize_paths(changed);
        self.import_graph.affected_files(&changed)
    }

    /// Returns module names for all files transitively affected by the given changed paths.
    /// Used to reload Python modules in the worker pool.
    pub fn affected_modules(&self, changed: &[PathBuf]) -> Vec<String> {
        let changed = Self::canonicalize_paths(changed);
        let affected = self.import_graph.affected_files(&changed);
        let modules = self.modules_in(&affected);
        debug!(
            "Affected_modules: {:?} → {:?}",
            changed
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            modules
        );
        modules
    }

    /// Returns only tests whose source file is transitively affected by the changed paths.
    pub fn tests_for_changed(&self, changed: &[PathBuf]) -> Vec<TestItem> {
        let tests = self.tests_in(&self.affected_files(changed));
        debug!(
            "Tests_for_changed: {:?} → {} tests",
            Self::canonicalize_paths(changed)
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            tests.len()
        );
        tests
    }

    fn modules_in(&self, files: &HashSet<PathBuf>) -> Vec<String> {
        let mut modules: Vec<String> = files
            .iter()
            .map(|p| crate::path_to_module(&self.root, p))
            .collect();
        modules.sort();
        modules
    }

    fn tests_in(&self, files: &HashSet<PathBuf>) -> Vec<TestItem> {
        self.tests()
            .into_iter()
            .filter(|t| {
                t.file_path
                    .as_ref()
                    .is_some_and(|rel| files.contains(&self.root.join(rel)))
            })
            .collect()
    }

    /// Returns all files that contain dynamic imports (`importlib.import_module()` or
    /// `__import__()`). These files are marked always-dirty: they are included in every
    /// `--changed` run and may produce stale module state in watch/server mode.
    pub fn dynamic_import_files(&self) -> Vec<PathBuf> {
        self.import_graph.always_dirty_files()
    }

    /// Returns `(file, line)` pairs for every `if __TRYKE_TESTING__:` statement
    /// that has an `elif` or `else` branch. Discovery silently drops these
    /// guards; the caller surfaces them as warnings so users don't debug
    /// missing tests from an unsupported guard shape.
    pub fn testing_guard_else_locations(&self) -> Vec<(PathBuf, u32)> {
        let mut lines: Vec<(PathBuf, u32)> = Vec::new();
        for (path, result) in &self.results {
            for line in &result.parsed.testing_guard_else_lines {
                lines.push((path.clone(), *line));
            }
        }
        lines.sort();
        lines
    }

    /// Returns a sorted summary of the import graph for all known files.
    pub fn import_graph_summary(&self) -> Vec<GraphEntry> {
        let mut entries: Vec<GraphEntry> = self
            .results
            .keys()
            .map(|file| {
                let imports = self
                    .import_graph
                    .imports_for(file)
                    .into_iter()
                    .map(|p| p.strip_prefix(&self.root).unwrap_or(p).to_path_buf())
                    .collect();
                let imported_by = self
                    .import_graph
                    .imported_by_for(file)
                    .into_iter()
                    .map(|p| p.strip_prefix(&self.root).unwrap_or(p).to_path_buf())
                    .collect();
                GraphEntry {
                    file: file.strip_prefix(&self.root).unwrap_or(file).to_path_buf(),
                    imports,
                    imported_by,
                }
            })
            .collect();
        entries.sort_by(|a, b| a.file.cmp(&b.file));
        entries
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tryke_testing::TestProject;

    use super::*;
    use crate::discover_from;

    fn make_project(files: &[(&str, &str)]) -> TestProject {
        TestProject::with_files(files.iter().copied()).expect("create test project")
    }

    fn make_discoverer(root: &Path, excludes: &[String], cache_dir: Option<&Path>) -> Discoverer {
        let project = Project::discover(root);
        Discoverer::from_parts(project.root(), project.src_roots(), excludes, cache_dir)
    }

    #[test]
    fn tests_returns_same_results_as_prior_rediscover() {
        let source = "@test\ndef test_hello():\n    pass\n";
        let dir = make_project(&[("test_example.py", source)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let mut from_rediscover = discoverer.rediscover();
        let mut from_tests = discoverer.tests();
        from_rediscover.sort_by(|a, b| a.name.cmp(&b.name));
        from_tests.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(from_rediscover.len(), from_tests.len());
        for (a, b) in from_rediscover.iter().zip(from_tests.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.module_path, b.module_path);
        }
    }

    #[test]
    fn discoverer_resolves_project_and_source_roots_from_child_directory() {
        let dir = make_project(&[
            ("src/package/util.py", "VALUE = 1\n"),
            (
                "src/package/test_root.py",
                "from package.util import VALUE\n@test\ndef test_root(): pass\n",
            ),
            (
                "src/package/nested/test_child.py",
                "from package.util import VALUE\n@test\ndef test_child(): pass\n",
            ),
        ]);
        fs::write(
            dir.root().join("pyproject.toml"),
            "[tool.tryke]\nsrc = [\"src\"]\n",
        )
        .expect("write pyproject");
        let child = dir.root().join("src/package/nested");
        let mut discoverer = make_discoverer(&child, &[], None);

        let tests = discoverer.rediscover();

        assert_eq!(
            discoverer.root(),
            dir.root()
                .canonicalize()
                .expect("canonicalize project root")
        );
        assert_eq!(tests.len(), 2);
        let affected = discoverer.tests_for_changed(&[dir.root().join("src/package/util.py")]);
        assert_eq!(
            affected.len(),
            2,
            "configured source roots must be anchored to the discovered project root"
        );
        assert!(
            dir.root().join(".tryke/cache/discovery-v1.bin").exists(),
            "default cache must be stored under the discovered project root"
        );
    }

    #[test]
    fn discoverer_returns_same_tests_as_discover_from() {
        let source = "@test\ndef test_hello():\n    pass\n";
        let dir = make_project(&[("test_example.py", source)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let mut from_discoverer = discoverer.rediscover();
        let mut from_discover = discover_from(dir.root());
        from_discoverer.sort_by(|a, b| a.name.cmp(&b.name));
        from_discover.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(from_discoverer.len(), from_discover.len());
        for (a, b) in from_discoverer.iter().zip(from_discover.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.module_path, b.module_path);
        }
    }

    #[test]
    fn discoverer_picks_up_file_changes() {
        let source_one = "@test\ndef test_one():\n    pass\n";
        let dir = make_project(&[("test_example.py", source_one)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let first = discoverer.rediscover();
        assert_eq!(first.len(), 1);
        let source_two = "@test\ndef test_one():\n    pass\n\n@test\ndef test_two():\n    pass\n";
        fs::write(dir.root().join("test_example.py"), source_two).expect("overwrite file");
        let second = discoverer.rediscover();
        assert_eq!(second.len(), 2);
    }

    #[test]
    fn apply_changes_updates_discovery_and_reports_impact() {
        let dir = make_project(&[("test_example.py", "@test\ndef test_one(): pass\n")]);
        let path = dir.root().join("test_example.py");
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();
        fs::write(&path, "@test\ndef test_two(): pass\n").expect("update test");

        let impact = discoverer.apply_changes(&[path]);

        assert_eq!(impact.affected_modules, vec!["test_example"]);
        assert_eq!(impact.affected_tests.len(), 1);
        assert_eq!(impact.affected_tests[0].name, "test_two");
    }

    #[test]
    fn discoverer_skips_discovery_when_ast_body_is_unchanged() {
        let source_one = "from tryke import test\n\n@test\ndef test_one():\n    pass\n# first\n";
        let dir = make_project(&[("test_example.py", source_one)]);
        let path = dir
            .root()
            .join("test_example.py")
            .canonicalize()
            .expect("canonicalize test file");
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        crate::filesystem::db::count_discover_file_executions_for(path.clone());

        let first = discoverer.rediscover();
        assert_eq!(first.len(), 1);
        assert_eq!(crate::filesystem::db::discover_file_executions(), 1);

        let source_two =
            "from tryke import test\n\n@test\ndef test_one():\n    pass\n# second comment\n";
        fs::write(&path, source_two).expect("overwrite with trivia-only change");
        let second = discoverer.rediscover_changed(std::slice::from_ref(&path));
        assert_eq!(second.len(), 1);
        assert_eq!(
            crate::filesystem::db::discover_file_executions(),
            1,
            "trivia-only source changes should not re-run discovery"
        );

        let source_three = "from tryke import test\n\n@test\ndef test_one():\n    pass\n\n@test\ndef test_two():\n    pass\n# second comment\n";
        fs::write(&path, source_three).expect("overwrite with AST change");
        let third = discoverer.rediscover_changed(std::slice::from_ref(&path));
        assert_eq!(third.len(), 2);
        assert_eq!(
            crate::filesystem::db::discover_file_executions(),
            2,
            "AST changes should re-run discovery"
        );
    }

    #[test]
    fn discoverer_saves_cache_under_custom_cache_dir() {
        let source = "@test\ndef test_hello():\n    pass\n";
        let dir = make_project(&[("test_example.py", source)]);
        let cache_dir = dir.root().join("custom-cache");
        let mut discoverer = make_discoverer(dir.root(), &[], Some(&cache_dir));

        discoverer.rediscover();

        assert!(cache_dir.join("discovery-v1.bin").exists());
        assert!(!dir.root().join(".tryke/cache/discovery-v1.bin").exists());
    }

    #[test]
    fn discoverer_saves_cache_under_resolved_configured_cache_dir() {
        let source = "@test\ndef test_hello():\n    pass\n";
        let dir = make_project(&[("test_example.py", source)]);
        fs::write(
            dir.root().join("pyproject.toml"),
            "[tool.tryke]\ncache_dir = \"configured-cache\"\n",
        )
        .expect("write pyproject");
        let project = Project::discover(dir.root());
        let mut discoverer = make_discoverer(dir.root(), &[], project.cache_dir());

        discoverer.rediscover();

        assert!(
            dir.root()
                .join("configured-cache/discovery-v1.bin")
                .exists()
        );
        assert!(!dir.root().join(".tryke/cache/discovery-v1.bin").exists());
    }

    #[test]
    fn discoverer_removes_deleted_file() {
        let source_a = "@test\ndef test_a():\n    pass\n";
        let source_b = "@test\ndef test_b():\n    pass\n";
        let dir = make_project(&[("test_a.py", source_a), ("test_b.py", source_b)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let first = discoverer.rediscover();
        assert_eq!(first.len(), 2);
        fs::remove_file(dir.root().join("test_b.py")).expect("remove file");
        let second = discoverer.rediscover();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].name, "test_a");
    }

    #[test]
    fn discoverer_changed_only_updates_given_paths() {
        let src_a = "@test\ndef test_a():\n    pass\n";
        let src_b = "@test\ndef test_b():\n    pass\n";
        let dir = make_project(&[("test_a.py", src_a), ("test_b.py", src_b)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let first = discoverer.rediscover();
        assert_eq!(first.len(), 2);

        // Modify both files on disk, but only notify about test_a
        let a_with_extra = "@test\ndef test_a():\n    pass\n\n@test\ndef test_a2():\n    pass\n";
        let b_renamed = "@test\ndef test_b_new():\n    pass\n";
        fs::write(dir.root().join("test_a.py"), a_with_extra).expect("overwrite a");
        fs::write(dir.root().join("test_b.py"), b_renamed).expect("overwrite b");

        let changed = vec![dir.root().join("test_a.py")];
        let second = discoverer.rediscover_changed(&changed);

        // test_a got the new test, but test_b still has old content (not re-read)
        let mut names: Vec<_> = second.iter().map(|t| t.name.as_str()).collect();
        names.sort_unstable();
        assert!(names.contains(&"test_a"), "test_a should be present");
        assert!(
            names.contains(&"test_a2"),
            "test_a2 should be present (new)"
        );
        assert!(names.contains(&"test_b"), "test_b should still be old name");
        assert!(!names.contains(&"test_b_new"), "test_b_new must not appear");
    }

    #[test]
    fn discoverer_changed_removes_deleted_file() {
        let src_a = "@test\ndef test_a():\n    pass\n";
        let src_b = "@test\ndef test_b():\n    pass\n";
        let dir = make_project(&[("test_a.py", src_a), ("test_b.py", src_b)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let first = discoverer.rediscover();
        assert_eq!(first.len(), 2);

        let path_b = dir.root().join("test_b.py");
        fs::remove_file(&path_b).expect("remove file");

        let second = discoverer.rediscover_changed(&[path_b]);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].name, "test_a");
    }

    #[test]
    fn discoverer_changed_adds_new_file() {
        let src_a = "@test\ndef test_a():\n    pass\n";
        let dir = make_project(&[("test_a.py", src_a)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let first = discoverer.rediscover();
        assert_eq!(first.len(), 1);

        let path_new = dir.root().join("test_new.py");
        fs::write(&path_new, "@test\ndef test_new():\n    pass\n").expect("write new file");

        let second = discoverer.rediscover_changed(&[path_new]);
        assert_eq!(second.len(), 2);
        let mut names: Vec<_> = second.iter().map(|t| t.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["test_a", "test_new"]);
    }

    #[test]
    fn tests_for_changed_returns_only_affected_tests() {
        let utils_src = "def helper(): pass\n";
        let test_foo_src = "from utils import helper\n@test\ndef test_foo():\n    pass\n";
        let test_bar_src = "from utils import helper\n@test\ndef test_bar():\n    pass\n";
        let isolated_src = "@test\ndef test_baz():\n    pass\n";
        let dir = make_project(&[
            ("utils.py", utils_src),
            ("test_foo.py", test_foo_src),
            ("test_bar.py", test_bar_src),
            ("test_baz.py", isolated_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let changed = vec![dir.root().join("utils.py")];
        let mut tests = discoverer.tests_for_changed(&changed);
        tests.sort_by(|a, b| a.name.cmp(&b.name));

        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"test_foo"), "test_foo should be affected");
        assert!(names.contains(&"test_bar"), "test_bar should be affected");
        assert!(
            !names.contains(&"test_baz"),
            "test_baz should not be affected"
        );
    }

    #[test]
    fn apply_changes_removes_the_files_of_a_folder_moved_away() {
        let dir = make_project(&[
            (
                "test_a.py",
                "import pkg.core\n@test\ndef uses_core(): pass\n",
            ),
            ("pkg/core.py", "VALUE = 1\n"),
            ("pkg/test_in.py", "@test\ndef moved(): pass\n"),
            ("pkg_other/test_b.py", "@test\ndef unrelated(): pass\n"),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();
        let names = |tests: &[TestItem]| -> Vec<String> {
            tests.iter().map(|test| test.name.clone()).collect()
        };

        let outside = tempfile::tempdir().expect("tempdir");
        fs::rename(dir.root().join("pkg"), outside.path().join("pkg")).expect("move folder");
        let impact = discoverer.apply_changes(&[dir.root().join("pkg")]);

        assert_eq!(names(&impact.affected_tests), ["uses_core"]);
        assert_eq!(names(&discoverer.tests()), ["unrelated", "uses_core"]);
    }

    #[test]
    fn apply_changes_removes_files_missing_from_a_replaced_folder() {
        let dir = make_project(&[
            (
                "test_a.py",
                "import pkg.core\n@test\ndef uses_core(): pass\n",
            ),
            ("pkg/core.py", "VALUE = 1\n"),
            ("pkg/test_kept.py", "@test\ndef kept(): pass\n"),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        // Only the folder is reported when another one takes its place.
        dir.remove_file("pkg/core.py").expect("remove core");
        let impact = discoverer.apply_changes(&[dir.root().join("pkg")]);

        let names: Vec<&str> = impact
            .affected_tests
            .iter()
            .map(|test| test.name.as_str())
            .collect();
        assert_eq!(names, ["uses_core"]);
        assert_eq!(discoverer.tests().len(), 2);
    }

    #[test]
    fn apply_changes_finds_new_and_changed_files_in_a_reported_folder() {
        let dir = make_project(&[
            ("pkg/test_same.py", "@test\ndef same(): pass\n"),
            ("pkg/test_edited.py", "@test\ndef before(): pass\n"),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();
        let mut affected = || -> Vec<String> {
            let impact = discoverer.apply_changes(&[dir.root().join("pkg")]);
            impact
                .affected_tests
                .into_iter()
                .map(|test| test.name)
                .collect()
        };
        assert!(affected().is_empty());

        for (path, source) in [
            (
                "pkg/test_edited.py",
                "@test\ndef edited(): pass\n# longer\n",
            ),
            ("pkg/sub/test_new.py", "@test\ndef new(): pass\n"),
            ("pkg/.hidden/test_hidden.py", "@test\ndef hidden(): pass\n"),
        ] {
            dir.write(path, source).expect("write");
        }

        assert_eq!(affected(), ["new", "edited"]);
        assert!(affected().is_empty());
    }

    #[test]
    fn apply_changes_ignores_a_late_event_for_a_file_found_in_a_folder() {
        let dir = make_project(&[("pkg/test_a.py", "@test\ndef a(): pass\n")]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();
        let folder = dir.root().join("pkg");
        let file = folder.join("test_a.py");
        let mut affected = |path: &Path| discoverer.apply_changes(&[path.into()]).affected_tests;

        fs::write(&file, "@test\ndef edited(): pass\n").expect("edit");
        assert_eq!(affected(&folder).len(), 1);
        assert!(affected(&file).is_empty(), "late event");

        fs::write(&file, "@test\ndef edited_again(): pass\n").expect("edit again");
        assert_eq!(affected(&file).len(), 1, "new edit");

        // Moving a file keeps its modification time.
        fs::write(&file, "@test\ndef moved(): pass\n").expect("edit");
        assert_eq!(affected(&folder).len(), 1);
        let away = dir.root().join("away.txt");
        fs::rename(&file, &away).expect("move away");
        assert!(affected(&file).is_empty());
        fs::rename(&away, &file).expect("move back");
        assert_eq!(affected(&file).len(), 1, "moved back");
    }

    #[test]
    fn apply_changes_relinks_an_import_when_the_file_it_used_is_deleted() {
        let dir = make_project(&[
            (
                "test_a.py",
                "import helper\n@test\ndef uses_helper(): pass\n",
            ),
            ("helper.py", "VALUE = 1\n"),
            ("helper/__init__.py", "VALUE = 2\n"),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();
        // Python picks the package while both exist.
        dir.remove_file("helper/__init__.py")
            .expect("remove package");
        discoverer.apply_changes(&[dir.root().join("helper/__init__.py")]);

        let module = dir.write("helper.py", "VALUE = 33\n").expect("edit module");
        let impact = discoverer.apply_changes(&[module]);

        assert_eq!(impact.affected_tests.len(), 1);
        assert_eq!(impact.affected_tests[0].name, "uses_helper");
    }

    #[test]
    fn apply_changes_reruns_tests_when_missing_import_appears_or_disappears() {
        let dir = make_project(&[
            (
                "test_a.py",
                "import helper\n@test\ndef uses_helper(): pass\n",
            ),
            ("test_b.py", "@test\ndef unrelated(): pass\n"),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();
        let helper = dir.root().join("helper.py");
        let mut assert_impact = |action: &str| {
            let impact = discoverer.apply_changes(std::slice::from_ref(&helper));
            let tests: Vec<&str> = impact
                .affected_tests
                .iter()
                .map(|t| t.name.as_str())
                .collect();
            assert_eq!(tests, ["uses_helper"], "after {action}");
            assert_eq!(
                impact.affected_modules,
                ["helper", "test_a"],
                "after {action}"
            );
        };

        fs::write(&helper, "VALUE = 1\n").expect("create helper");
        assert_impact("create");
        fs::write(&helper, "VALUE = 22\n").expect("edit helper");
        assert_impact("edit");
        fs::remove_file(&helper).expect("delete helper");
        assert_impact("delete");
        fs::write(&helper, "VALUE = 1\n").expect("recreate helper");
        assert_impact("recreate");
    }

    #[test]
    fn affected_modules_returns_module_names() {
        let utils_src = "def helper(): pass\n";
        let test_foo_src = "from utils import helper\n@test\ndef test_foo():\n    pass\n";
        let dir = make_project(&[("utils.py", utils_src), ("test_foo.py", test_foo_src)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let changed = vec![dir.root().join("utils.py")];
        let mut modules = discoverer.affected_modules(&changed);
        modules.sort();

        assert!(modules.contains(&"test_foo".to_string()));
        assert!(modules.contains(&"utils".to_string()));
    }

    #[test]
    fn import_graph_summary_shows_edges() {
        let utils_src = "def helper(): pass\n";
        let test_foo_src = "from utils import helper\n@test\ndef test_foo():\n    pass\n";
        let dir = make_project(&[("utils.py", utils_src), ("test_foo.py", test_foo_src)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let summary = discoverer.import_graph_summary();
        let utils_entry = summary
            .iter()
            .find(|e| e.file == Path::new("utils.py"))
            .expect("utils.py entry");
        assert!(utils_entry.imports.is_empty());
        assert!(
            utils_entry
                .imported_by
                .contains(&PathBuf::from("test_foo.py"))
        );

        let foo_entry = summary
            .iter()
            .find(|e| e.file == Path::new("test_foo.py"))
            .expect("test_foo.py entry");
        assert!(foo_entry.imports.contains(&PathBuf::from("utils.py")));
        assert!(foo_entry.imported_by.is_empty());
    }

    #[test]
    fn tests_for_changed_dotted_absolute_import() {
        let auth_src = "def login(): pass\n";
        let test_auth_src =
            "from src.services.auth import login\n@test\ndef test_login():\n    pass\n";
        let isolated_src = "@test\ndef test_other():\n    pass\n";
        let dir = make_project(&[
            ("src/__init__.py", ""),
            ("src/services/__init__.py", ""),
            ("src/services/auth.py", auth_src),
            ("tests/test_auth.py", test_auth_src),
            ("tests/test_other.py", isolated_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let changed = vec![dir.root().join("src/services/auth.py")];
        let tests = discoverer.tests_for_changed(&changed);
        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"test_login"),
            "test_login should be affected by change to src/services/auth.py, got: {names:?}"
        );
        assert!(
            !names.contains(&"test_other"),
            "test_other should not be affected"
        );
    }

    #[test]
    fn tests_for_changed_absolute_imported_submodule() {
        let dir = make_project(&[
            ("pkg/__init__.py", ""),
            ("pkg/helpers.py", "def helper(): pass\n"),
            (
                "tests/test_helpers.py",
                "from pkg import helpers\n@test\ndef test_helper_user():\n    pass\n",
            ),
            (
                "tests/test_other.py",
                "@test\ndef test_other():\n    pass\n",
            ),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let changed = vec![dir.root().join("pkg/helpers.py")];
        let tests = discoverer.tests_for_changed(&changed);
        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"test_helper_user"),
            "test_helper_user should be affected by change to pkg/helpers.py, got: {names:?}"
        );
        assert!(
            !names.contains(&"test_other"),
            "test_other should not be affected"
        );
    }

    #[test]
    fn tests_for_changed_canonical_vs_noncanonical_paths() {
        let auth_src = "def login(): pass\n";
        let test_auth_src =
            "from src.services.auth import login\n@test\ndef test_login():\n    pass\n";
        let dir = make_project(&[
            ("src/__init__.py", ""),
            ("src/services/__init__.py", ""),
            ("src/services/auth.py", auth_src),
            ("tests/test_auth.py", test_auth_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        // Simulate canonical path (e.g. macOS /private/var vs /var, or watcher paths)
        let canonical = dir
            .root()
            .join("src/services/auth.py")
            .canonicalize()
            .expect("canonicalize");
        let tests = discoverer.tests_for_changed(&[canonical]);
        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"test_login"),
            "should find test_login even with canonical changed path, got: {names:?}"
        );
    }

    #[test]
    fn import_graph_summary_connected_only_filter() {
        let utils_src = "def helper(): pass\n";
        let test_foo_src = "from utils import helper\n@test\ndef test_foo():\n    pass\n";
        let isolated_src = "@test\ndef test_isolated():\n    pass\n";
        let dir = make_project(&[
            ("utils.py", utils_src),
            ("test_foo.py", test_foo_src),
            ("test_isolated.py", isolated_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let summary = discoverer.import_graph_summary();
        let connected: Vec<_> = summary
            .iter()
            .filter(|e| !e.imports.is_empty() || !e.imported_by.is_empty())
            .collect();
        let files: Vec<&PathBuf> = connected.iter().map(|e| &e.file).collect();
        assert!(files.contains(&&PathBuf::from("utils.py")));
        assert!(files.contains(&&PathBuf::from("test_foo.py")));
        assert!(!files.contains(&&PathBuf::from("test_isolated.py")));
    }

    #[test]
    fn dynamic_import_file_always_included_in_tests_for_changed() {
        let dynamic_src = "import importlib\nmod = importlib.import_module('utils')\n@test\ndef test_dyn():\n    pass\n";
        let static_src = "@test\ndef test_static():\n    pass\n";
        let utils_src = "def helper(): pass\n";
        let dir = make_project(&[
            ("test_dynamic.py", dynamic_src),
            ("test_static.py", static_src),
            ("utils.py", utils_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        // Change only utils.py — test_dynamic should be included because it has dynamic imports
        let changed = vec![dir.root().join("utils.py")];
        let tests = discoverer.tests_for_changed(&changed);
        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"test_dyn"),
            "test_dyn should be included (always-dirty), got: {names:?}"
        );
        assert!(
            !names.contains(&"test_static"),
            "test_static should not be affected"
        );
    }

    #[test]
    fn dynamic_import_files_reflects_always_dirty() {
        let dynamic_src = "import importlib\nmod = importlib.import_module('utils')\nfrom tryke import test\n@test\ndef test_dyn():\n    pass\n";
        let static_src = "from tryke import test\n@test\ndef test_static():\n    pass\n";
        let dir = make_project(&[
            ("test_dynamic.py", dynamic_src),
            ("test_static.py", static_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let files = discoverer.dynamic_import_files();
        let names: Vec<&str> = files
            .iter()
            .filter_map(|p| p.file_name())
            .filter_map(|n| n.to_str())
            .collect();
        assert!(
            names.contains(&"test_dynamic.py"),
            "test_dynamic.py should be in dynamic_import_files, got: {names:?}"
        );
        assert!(
            !names.contains(&"test_static.py"),
            "test_static.py should not be in dynamic_import_files"
        );
    }

    #[test]
    fn dynamic_import_cleared_when_removed_from_source() {
        let dynamic_src = "import importlib\nmod = importlib.import_module('foo')\n@test\ndef test_dyn():\n    pass\n";
        let dir = make_project(&[("test_dynamic.py", dynamic_src)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        // Rewrite without dynamic import
        let static_src = "@test\ndef test_dyn():\n    pass\n";
        fs::write(dir.root().join("test_dynamic.py"), static_src).expect("write");
        discoverer.rediscover_changed(&[dir.root().join("test_dynamic.py")]);

        // Now changing an unrelated file should NOT include test_dynamic
        let changed = vec![dir.root().join("unrelated.py")];
        let tests = discoverer.tests_for_changed(&changed);
        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert!(
            !names.contains(&"test_dyn"),
            "test_dyn should no longer be always-dirty, got: {names:?}"
        );
    }

    #[test]
    fn absolute_import_resolves_under_configured_src_root() {
        // Mirrors the real-world tryke layout: package under `python/` is
        // a top-level import root, but the test file that imports it
        // lives at the repo root alongside `tests/`. Without `src =
        // ["python"]` in the config, `from mypkg.mod import X` would
        // resolve to `<root>/mypkg/mod.py` — which doesn't exist — and
        // the import graph edge would be dropped.
        let dir = make_project(&[
            (
                "pyproject.toml",
                "[tool.tryke]\nsrc = [\".\", \"python\"]\n",
            ),
            ("python/mypkg/__init__.py", "# package marker\n"),
            ("python/mypkg/mod.py", "def value() -> int:\n    return 1\n"),
            (
                "tests/test_mod.py",
                "from mypkg.mod import value\n\n@test\ndef test_value():\n    assert value() == 1\n",
            ),
        ]);

        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let entries = discoverer.import_graph_summary();
        let test_entry = entries
            .iter()
            .find(|e| e.file == Path::new("tests/test_mod.py"))
            .expect("tests/test_mod.py in graph");
        assert!(
            test_entry
                .imports
                .iter()
                .any(|p| p == Path::new("python/mypkg/mod.py")),
            "test_mod.py should import python/mypkg/mod.py via src=[\"python\"]; got {:?}",
            test_entry.imports
        );
    }

    #[test]
    fn absolute_import_without_src_root_does_not_resolve() {
        // Default `src = ["."]` means `from mypkg.mod import X` only
        // looks under the project root. The file lives under python/
        // so the import edge is dropped — this is the pre-src behavior
        // we want to preserve for projects without a python-source layout.
        let dir = make_project(&[
            ("python/mypkg/__init__.py", "# package marker\n"),
            ("python/mypkg/mod.py", "def value() -> int:\n    return 1\n"),
            (
                "test_mod.py",
                "from mypkg.mod import value\n\n@test\ndef test_value():\n    assert value() == 1\n",
            ),
        ]);

        let mut discoverer = make_discoverer(dir.root(), &[], None);
        discoverer.rediscover();

        let entries = discoverer.import_graph_summary();
        let test_entry = entries
            .iter()
            .find(|e| e.file == Path::new("test_mod.py"))
            .expect("test_mod.py in graph");
        assert!(
            test_entry.imports.is_empty(),
            "without src=[\"python\"], mypkg.mod should not resolve; got {:?}",
            test_entry.imports
        );
    }

    #[test]
    fn rediscover_restricted_skips_import_graph() {
        // utils.py is imported by test_foo.py. After rediscover_restricted
        // walks only test_foo.py, the import graph must remain empty —
        // proving phase 5 was skipped. The discovered tests must still
        // come from the restricted file.
        let utils_src = "def helper(): pass\n";
        let test_foo_src = "from utils import helper\n@test\ndef test_foo():\n    pass\n";
        let other_src = "@test\ndef test_other():\n    pass\n";
        let dir = make_project(&[
            ("utils.py", utils_src),
            ("test_foo.py", test_foo_src),
            ("test_other.py", other_src),
        ]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let walk_roots = vec![dir.root().join("test_foo.py")];
        let tests = discoverer.rediscover_restricted(&walk_roots);

        let names: Vec<&str> = tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["test_foo"], "got: {names:?}");

        let summary = discoverer.import_graph_summary();
        let with_edges: Vec<&Path> = summary
            .iter()
            .filter(|e| !e.imports.is_empty() || !e.imported_by.is_empty())
            .map(|e| e.file.as_path())
            .collect();
        assert!(
            with_edges.is_empty(),
            "phase 5 was skipped, so no import edges should be recorded; got entries with edges: {with_edges:?}"
        );
    }

    #[test]
    fn rediscover_restricted_marks_dynamic_imports_for_warnings() {
        // Even though we skip the full graph build, dynamic-import
        // warnings still need to surface for the walked subset.
        let dynamic_src = "import importlib\nmod = importlib.import_module('os')\nfrom tryke import test\n@test\ndef test_dyn(): pass\n";
        let dir = make_project(&[("test_dyn.py", dynamic_src)]);
        let mut discoverer = make_discoverer(dir.root(), &[], None);
        let walk_roots = vec![dir.root().join("test_dyn.py")];
        discoverer.rediscover_restricted(&walk_roots);

        let dyn_files = discoverer.dynamic_import_files();
        let names: Vec<&str> = dyn_files
            .iter()
            .filter_map(|p| p.file_name())
            .filter_map(|n| n.to_str())
            .collect();
        assert!(
            names.contains(&"test_dyn.py"),
            "dynamic-import file should be tracked: {names:?}"
        );
    }
}
