use std::{
    collections::HashSet,
    env,
    future::Future,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use console::{Key, Term};
use log::{LevelFilter, debug, warn};
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tryke_config::Project;
use tryke_discovery::{Discoverer, DiscoveryOptions, SchedulingHistory};
use tryke_reporter::{Reporter, build_reporter, reporter::WatchIdleInfo};
use tryke_runner::{DistMode, ScheduleOptions, WorkerPool, WorkerPoolOptions, plan_work_units};
use tryke_types::{
    ChangedSelectionSummary, DiscoveryWarning, DiscoveryWarningKind, HookItem, RunSummary,
    TestOutcome, filter::TestFilter,
};
use tryke_watcher::{FileChangeBatch, FileWatcher};

use super::CommandOrigin;
use super::debug_terminal::DebugTerminal;
use crate::ExitStatus;
use crate::cli::{GlobalArgs, TestArgs};
use crate::logging::LogConfig;

#[derive(Debug, Eq, PartialEq)]
enum Interruptible<T> {
    Completed(T),
    Interrupted,
}

async fn run_interruptibly<T>(
    run: impl Future<Output = Result<T>>,
    cancellation: &CancellationToken,
) -> Result<Interruptible<T>> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Ok(Interruptible::Interrupted),
        result = run => result.map(Interruptible::Completed),
    }
}

fn resolve_interruptible<T>(
    result: Result<Interruptible<T>>,
    reporter: &mut dyn Reporter,
) -> Result<Option<T>> {
    match result {
        Ok(Interruptible::Completed(value)) => Ok(Some(value)),
        Ok(Interruptible::Interrupted) => {
            reporter.cleanup();
            Ok(None)
        }
        Err(error) => {
            reporter.cleanup();
            Err(error)
        }
    }
}

/// Runs a synchronous discovery operation on Tokio's blocking pool, then
/// returns ownership of the discoverer with the operation's output.
async fn with_discoverer<T: Send + 'static>(
    mut discoverer: Discoverer,
    operation: impl FnOnce(&mut Discoverer) -> T + Send + 'static,
) -> Result<(Discoverer, T)> {
    tokio::task::spawn_blocking(move || {
        let output = operation(&mut discoverer);
        (discoverer, output)
    })
    .await
    .context("Discovery task failed")
}

pub(crate) async fn run_test_command(
    args: TestArgs,
    global: &GlobalArgs,
    origin: CommandOrigin,
    logging: LogConfig,
    cancellation: CancellationToken,
) -> Result<ExitStatus> {
    let log_level = logging.level();
    let verbosity = logging.reporter_verbosity();

    let maxfail = if args.fail_fast {
        Some(1)
    } else {
        args.maxfail
    };

    let mut reporter = build_reporter(
        args.reporter.kind(),
        verbosity,
        global.no_progress,
        !args.pdb,
    );
    let cwd = env::current_dir()?;
    let project = Project::load(
        args.root.as_deref().unwrap_or(&cwd),
        global.config_file.as_deref(),
        args.project_options(global),
    )?;

    if args.watch {
        reporter.set_subcommand_label(match origin {
            CommandOrigin::Bare => "tryke",
            CommandOrigin::Explicit => "tryke test --watch",
        });

        reporter.set_watch_hint(Some("Waiting for file changes...".into()));

        let test_filter =
            TestFilter::from_args(&[], args.filter.as_deref(), args.markers.as_deref())
                .map_err(|error| anyhow::anyhow!(error))?;

        let result = run_watch(
            &mut *reporter,
            &project,
            log_level,
            &test_filter,
            maxfail,
            args.workers,
            args.dist.into(),
            args.all,
            args.now,
            &cancellation,
        )
        .await;

        if resolve_interruptible(result, &mut *reporter)?.is_none() {
            return Ok(ExitStatus::Interrupted);
        }

        return Ok(ExitStatus::Success);
    }

    let test_filter =
        TestFilter::from_args(&args.paths, args.filter.as_deref(), args.markers.as_deref())
            .map_err(|error| anyhow::anyhow!(error))?;

    let discovery_start = Instant::now();

    let discovery = with_discoverer(Discoverer::new(&project), move |discoverer| {
        let discovered = discoverer.discover(DiscoveryOptions {
            paths: &test_filter.path_specs,
            changed: args.changed,
            changed_first: args.changed_first,
            base_branch: args.base_branch.as_deref(),
        });
        (args, test_filter, discovered)
    });
    let result = run_interruptibly(discovery, &cancellation).await;
    let Some((discoverer, (args, test_filter, discovered))) =
        resolve_interruptible(result, &mut *reporter)?
    else {
        return Ok(ExitStatus::Interrupted);
    };

    for warning in &discovered.warnings {
        reporter.on_discovery_warning(warning);
    }

    let tests = test_filter.apply(discovered.tests);

    let discovery_duration = discovery_start.elapsed();

    let changed_selection = discovered
        .changed_files
        .map(|changed_files| ChangedSelectionSummary {
            changed_files,
            affected_tests: tests.len(),
        });

    if args.collect_only {
        reporter.on_collect_complete(&tests);
        return Ok(ExitStatus::Success);
    }

    // Held until the workers are gone, then restores the terminal.
    let _terminal = args.pdb.then(DebugTerminal::open).transpose()?;

    let history = discoverer.load_scheduling_history();
    // let mut _snapshots = SnapshotRun::begin(SnapshotRunOptions {
    //     root: project.root().into(),
    //     mode: args.snapshot_mode.to_wire(),
    // })?;

    let result = run_tests(
        &mut *reporter,
        &project,
        log_level,
        tests,
        &discovered.hooks,
        maxfail,
        args.workers,
        args.dist.into(),
        args.pdb,
        Some(discovery_duration),
        changed_selection,
        &cancellation,
        history,
        &discovered.priority_ids,
    )
    .await;

    let Some(summary) = resolve_interruptible(result, &mut *reporter)? else {
        return Ok(ExitStatus::Interrupted);
    };

    if summary.failed > 0 || summary.errors > 0 {
        Ok(ExitStatus::Failure)
    } else {
        Ok(ExitStatus::Success)
    }
}

#[expect(clippy::too_many_arguments)]
async fn run_tests(
    reporter: &mut dyn Reporter,
    project: &Project,
    log_level: LevelFilter,
    tests: Vec<tryke_types::TestItem>,
    hooks: &[HookItem],
    maxfail: Option<usize>,
    workers: usize,
    dist: DistMode,
    pdb: bool,
    discovery_duration: Option<Duration>,
    changed_selection: Option<ChangedSelectionSummary>,
    cancellation: &CancellationToken,
    mut history: SchedulingHistory,
    priority_ids: &HashSet<String>,
) -> Result<Interruptible<RunSummary>> {
    let pool = WorkerPool::spawn(
        project,
        WorkerPoolOptions {
            size: workers,
            python_path: None,
            log_level,
            warm: true,
            pdb,
        },
    )
    .await;

    let run_result = run_interruptibly(
        report_cycle(
            reporter,
            tests,
            hooks,
            &pool,
            maxfail,
            dist,
            discovery_duration,
            changed_selection,
            &mut history,
            priority_ids,
        ),
        cancellation,
    )
    .await;
    // Durations from a debug run include the time spent at the prompt.
    if !pdb {
        save_scheduling_history(&mut history);
    }
    let shutdown_result = pool.shutdown().await;

    combine_shutdown(run_result, shutdown_result)
}

fn combine_shutdown<T>(result: Result<T>, shutdown_result: Result<()>) -> Result<T> {
    match (result, shutdown_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(shutdown_error)) => Err(shutdown_error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(shutdown_error)) => Err(error.context(format!(
            "Worker pool shutdown also failed: {shutdown_error:#}"
        ))),
    }
}

/// History is advisory: a failed write must never change the run outcome.
fn save_scheduling_history(history: &mut SchedulingHistory) {
    if let Err(error) = history.save() {
        warn!("Failed to save scheduling history: {error}");
    }
}

fn flush_buffer(
    file: &Option<std::path::PathBuf>,
    buffers: &mut std::collections::HashMap<
        Option<std::path::PathBuf>,
        Vec<(usize, tryke_types::TestResult)>,
    >,
    reporter: &mut dyn Reporter,
) {
    if let Some(mut buf) = buffers.remove(file) {
        buf.sort_by_key(|(idx, _)| *idx);
        for (_, result) in buf {
            reporter.on_test_complete(&result);
        }
    }
}

#[expect(clippy::too_many_arguments)]
async fn report_cycle(
    reporter: &mut dyn Reporter,
    tests: Vec<tryke_types::TestItem>,
    hooks: &[HookItem],
    pool: &WorkerPool,
    maxfail: Option<usize>,
    dist: DistMode,
    discovery_duration: Option<Duration>,
    changed_selection: Option<ChangedSelectionSummary>,
    history: &mut SchedulingHistory,
    priority_ids: &HashSet<String>,
) -> Result<RunSummary> {
    use std::collections::HashMap;
    use std::path::PathBuf;

    let file_count = tests
        .iter()
        .filter_map(|t| t.file_path.as_ref())
        .collect::<HashSet<_>>()
        .len();

    let start_time = chrono::Local::now().format("%H:%M:%S").to_string();

    // Build the discovery-order index and per-file expected counts before
    // partitioning so short-circuit tests are included.
    let discovery_order: HashMap<String, usize> =
        tests.iter().enumerate().map(|(i, t)| (t.id(), i)).collect();

    let mut expected_per_file: HashMap<Option<PathBuf>, usize> = HashMap::new();
    for t in &tests {
        *expected_per_file.entry(t.file_path.clone()).or_default() += 1;
    }

    let start = Instant::now();
    reporter.on_run_start(&tests);

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut errors = 0usize;
    let mut xfailed = 0usize;
    let mut todo = 0usize;

    type FileBuffer = Vec<(usize, tryke_types::TestResult)>;
    let mut buffers: HashMap<Option<PathBuf>, FileBuffer> = HashMap::new();

    // Short-circuit skip/todo tests and buffer them instead of reporting eagerly.
    let (runnable_tests, shortcircuit): (Vec<_>, Vec<_>) = tests
        .into_iter()
        .partition(|t| t.skip.is_none() && t.todo.is_none());

    for t in shortcircuit {
        let outcome = if t.todo.is_some() {
            todo += 1;
            TestOutcome::Todo {
                description: t.todo.clone(),
            }
        } else {
            skipped += 1;
            TestOutcome::Skipped {
                reason: t.skip.clone(),
            }
        };
        let result = tryke_types::TestResult {
            test: t,
            outcome,
            duration: Duration::ZERO,
            stdout: String::new(),
            stderr: String::new(),
        };
        let idx = discovery_order
            .get(&result.test.id())
            .copied()
            .unwrap_or(usize::MAX);
        let file = result.test.file_path.clone();
        buffers.entry(file).or_default().push((idx, result));
    }

    let mut hit_maxfail = false;
    let partition = plan_work_units(
        runnable_tests,
        hooks,
        dist,
        ScheduleOptions {
            history: Some(history.entries()),
            first: Some(priority_ids),
        },
    );
    for warning in &partition.warnings {
        reporter.on_discovery_warning(warning);
    }

    let mut stream = pool.submit(partition.units)?;

    while let Some(result) = stream.next().await {
        history.record(&result);
        match &result.outcome {
            TestOutcome::Passed => passed += 1,
            TestOutcome::Failed { .. } | TestOutcome::XPassed => failed += 1,
            TestOutcome::Skipped { .. } => skipped += 1,
            TestOutcome::Error { .. } => errors += 1,
            TestOutcome::XFailed { .. } => xfailed += 1,
            TestOutcome::Todo { .. } => todo += 1,
        }

        let idx = discovery_order
            .get(&result.test.id())
            .copied()
            .unwrap_or(usize::MAX);

        let file = result.test.file_path.clone();

        buffers.entry(file.clone()).or_default().push((idx, result));

        // Flush when this file's buffer is complete.
        if let Some(&expected) = expected_per_file.get(&file)
            && buffers.get(&file).is_some_and(|b| b.len() >= expected)
        {
            flush_buffer(&file, &mut buffers, reporter);
        }

        if let Some(max) = maxfail
            && failed >= max
        {
            hit_maxfail = true;
            // Wait for started units to finish fixture teardown before the
            // pool is restarted or shut down, either of which kills workers.
            stream.stop().await;
            break;
        }
    }

    // Flush any remaining buffered files, including partial files from maxfail.
    if hit_maxfail || !buffers.is_empty() {
        let mut remaining: Vec<(usize, Option<PathBuf>)> = buffers
            .iter()
            .map(|(file, buf)| {
                let min_idx = buf.iter().map(|(idx, _)| *idx).min().unwrap_or(usize::MAX);
                (min_idx, file.clone())
            })
            .collect();
        remaining.sort_by_key(|(idx, _)| *idx);
        for (_, file) in remaining {
            flush_buffer(&file, &mut buffers, reporter);
        }
    }

    let summary = RunSummary {
        passed,
        failed,
        skipped,
        errors,
        xfailed,
        todo,
        duration: discovery_duration.unwrap_or_default() + start.elapsed(),
        discovery_duration,
        test_duration: Some(start.elapsed()),
        file_count,
        start_time: Some(start_time),
        changed_selection,
    };
    reporter.on_run_complete(&summary);
    Ok(summary)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchKeyAction {
    Quit,
    RunAll,
    ClearResults,
    Ignore,
}

enum WatchLoopEvent {
    Command(WatchKeyAction),
    Files(FileChangeBatch),
    WatcherClosed,
}

fn watch_key_action(key: Key) -> WatchKeyAction {
    match key {
        Key::Char('q' | 'Q') | Key::Escape => WatchKeyAction::Quit,
        Key::Enter => WatchKeyAction::RunAll,
        Key::Char('c' | 'C') => WatchKeyAction::ClearResults,
        _ => WatchKeyAction::Ignore,
    }
}

/// Spawns a thread that forwards terminal commands to the async watch loop.
fn spawn_key_listener() -> tokio::sync::mpsc::UnboundedReceiver<WatchKeyAction> {
    use std::io::IsTerminal;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

    if !std::io::stdin().is_terminal() {
        return rx;
    }

    let term = Term::stdout();

    std::thread::spawn(move || {
        while let Ok(key) = term.read_key() {
            let action = watch_key_action(key);
            match action {
                WatchKeyAction::Quit => {
                    let _ = tx.send(action);
                    break;
                }
                WatchKeyAction::RunAll | WatchKeyAction::ClearResults => {
                    let _ = tx.send(action);
                }
                WatchKeyAction::Ignore => continue,
            }
        }
    });

    rx
}

fn emit_discovery_warnings(reporter: &mut dyn Reporter, discoverer: &Discoverer) {
    for path in discoverer.dynamic_import_files() {
        let message = format!(
            "{} — dynamic imports found; will always re-run in watch mode",
            path.display()
        );
        reporter.on_discovery_warning(&DiscoveryWarning {
            file_path: path,
            kind: DiscoveryWarningKind::DynamicImports,
            message,
        });
    }
    for (path, line) in discoverer.testing_guard_else_locations() {
        let message = format!(
            "{}:{line} — `if __TRYKE_TESTING__:` has elif/else; tests inside will NOT be \
             discovered. Move production fallback code above or below the guard.",
            path.display()
        );
        reporter.on_discovery_warning(&DiscoveryWarning {
            file_path: path,
            kind: DiscoveryWarningKind::TestingGuardHasElseBranch,
            message,
        });
    }
}

fn clear_watch_results(reporter: &mut dyn Reporter) {
    reporter.on_watch_results_cleared(&WatchIdleInfo {
        hint: "Results cleared. Waiting for file changes...",
        start_time: None,
        discovery_duration: None,
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "Watch cycle inputs are passed explicitly to preserve the existing lifecycle."
)]
async fn run_watch_cycle(
    reporter: &mut dyn Reporter,
    tests: Vec<tryke_types::TestItem>,
    hooks: &[HookItem],
    pool: &WorkerPool,
    maxfail: Option<usize>,
    dist: DistMode,
    discovery_duration: Option<Duration>,
    history: &mut SchedulingHistory,
) {
    // A worker that misses the restart deadline is still running the previous
    // interpreter. Skipping the cycle costs the user a re-save; running it
    // would report results from stale code as if they were current.
    if let Err(error) = pool.restart_workers().await {
        warn!("Watch: {error:#}");
        reporter.on_watch_idle(&WatchIdleInfo {
            hint: "Worker restart failed — skipped this run. Waiting for file changes...",
            start_time: None,
            discovery_duration: None,
        });
        return;
    }

    // Watch has no `--changed-first`, so there are no explicit priorities.
    let no_priority = HashSet::new();
    if let Err(e) = report_cycle(
        reporter,
        tests,
        hooks,
        pool,
        maxfail,
        dist,
        discovery_duration,
        None,
        history,
        &no_priority,
    )
    .await
    {
        debug!("Watch: report_cycle errored: {e}");
    }
    save_scheduling_history(history);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Watch cycle inputs are passed explicitly to preserve the existing lifecycle."
)]
async fn run_initial_cycle(
    reporter: &mut dyn Reporter,
    discoverer: Discoverer,
    test_filter: &TestFilter,
    pool: &WorkerPool,
    maxfail: Option<usize>,
    dist: DistMode,
    run_now: bool,
    history: &mut SchedulingHistory,
) -> Result<Discoverer> {
    reporter.arm_clear();

    let disc_start = Instant::now();
    let (discoverer, initial_tests) = with_discoverer(discoverer, Discoverer::rediscover).await?;
    let disc_dur = disc_start.elapsed();

    emit_discovery_warnings(reporter, &discoverer);

    if run_now {
        let tests = test_filter.apply(initial_tests);
        let hooks = discoverer.hooks();

        run_watch_cycle(
            reporter,
            tests,
            &hooks,
            pool,
            maxfail,
            dist,
            Some(disc_dur),
            history,
        )
        .await;
    } else {
        let start_time = chrono::Local::now().format("%H:%M:%S").to_string();

        reporter.on_watch_idle(&WatchIdleInfo {
            hint: "Waiting for file changes...",
            start_time: Some(&start_time),
            discovery_duration: Some(disc_dur),
        });
    }

    Ok(discoverer)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Watch options map directly to CLI flags; grouping into a struct would add indirection without clear benefit."
)]
async fn run_watch(
    reporter: &mut dyn Reporter,
    project: &Project,
    log_level: LevelFilter,
    test_filter: &TestFilter,
    maxfail: Option<usize>,
    workers: usize,
    dist: DistMode,
    all_tests: bool,
    run_now: bool,
    cancellation: &CancellationToken,
) -> Result<Interruptible<()>> {
    let pool = WorkerPool::spawn(
        project,
        WorkerPoolOptions {
            size: workers,
            python_path: None,
            log_level,
            warm: false,
            pdb: false,
        },
    )
    .await;

    let discoverer = Discoverer::new(project);
    let mut history = discoverer.load_scheduling_history();
    let run_result = run_interruptibly(
        run_watch_loop(
            reporter,
            project,
            test_filter,
            &pool,
            maxfail,
            dist,
            all_tests,
            run_now,
            discoverer,
            &mut history,
        ),
        cancellation,
    )
    .await;
    // Keeps results received by an interrupted cycle.
    save_scheduling_history(&mut history);
    let shutdown_result = pool.shutdown().await;

    combine_shutdown(run_result, shutdown_result)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Watch options map directly to CLI flags; grouping into a struct would add indirection without clear benefit."
)]
async fn run_watch_loop(
    reporter: &mut dyn Reporter,
    project: &Project,
    test_filter: &TestFilter,
    pool: &WorkerPool,
    maxfail: Option<usize>,
    dist: DistMode,
    all_tests: bool,
    run_now: bool,
    discoverer: Discoverer,
    history: &mut SchedulingHistory,
) -> Result<()> {
    let root = project.root();
    let excludes = &project.discovery().exclude;
    let mut discoverer = run_initial_cycle(
        reporter,
        discoverer,
        test_filter,
        pool,
        maxfail,
        dist,
        run_now,
        history,
    )
    .await?;

    let mut watcher = FileWatcher::spawn(root, excludes)?;
    let mut commands = spawn_key_listener();

    loop {
        let event = tokio::select! {
            batch = watcher.next_batch() => match batch? {
                Some(batch) => WatchLoopEvent::Files(batch),
                None => WatchLoopEvent::WatcherClosed,
            },
            Some(command) = commands.recv() => WatchLoopEvent::Command(command),
        };

        let paths = match event {
            WatchLoopEvent::Command(WatchKeyAction::Quit) | WatchLoopEvent::WatcherClosed => break,
            WatchLoopEvent::Command(WatchKeyAction::RunAll)
            | WatchLoopEvent::Files(FileChangeBatch::Rescan) => {
                watcher.discard_pending()?;
                reporter.arm_clear();
                let disc_start = Instant::now();
                let raw_tests;
                (discoverer, raw_tests) =
                    with_discoverer(discoverer, Discoverer::rediscover).await?;
                let tests = test_filter.apply(raw_tests);
                let hooks = discoverer.hooks();
                let disc_dur = Some(disc_start.elapsed());
                emit_discovery_warnings(reporter, &discoverer);
                run_watch_cycle(
                    reporter, tests, &hooks, pool, maxfail, dist, disc_dur, history,
                )
                .await;
                continue;
            }
            WatchLoopEvent::Command(WatchKeyAction::ClearResults) => {
                clear_watch_results(reporter);
                continue;
            }
            WatchLoopEvent::Command(WatchKeyAction::Ignore) => continue,
            WatchLoopEvent::Files(FileChangeBatch::Paths(paths)) => paths,
        };

        debug!(
            "Watch: file change batch — {} path(s) changed: {}",
            paths.len(),
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );

        reporter.arm_clear();

        let discovery_start = Instant::now();
        let change_impact;
        (discoverer, change_impact) = with_discoverer(discoverer, move |discoverer| {
            discoverer.apply_changes(&paths)
        })
        .await?;
        let discovery_duration = Some(discovery_start.elapsed());

        if change_impact.paths.is_empty() {
            debug!("Watch: no eligible paths after discovery filtering");
            continue;
        }

        let raw_tests = if all_tests {
            discoverer.tests()
        } else {
            change_impact.affected_tests
        };

        let tests = test_filter.apply(raw_tests);
        let hooks = discoverer.hooks();

        emit_discovery_warnings(reporter, &discoverer);

        run_watch_cycle(
            reporter,
            tests,
            &hooks,
            pool,
            maxfail,
            dist,
            discovery_duration,
            history,
        )
        .await;
    }

    Ok(())
}

#[cfg(test)]
mod interrupt_tests {
    use std::future::ready;

    use clap::Parser;

    use super::*;

    #[derive(Default)]
    struct CleanupReporter {
        cleanup_calls: usize,
    }

    impl Reporter for CleanupReporter {
        fn on_run_start(&mut self, _tests: &[tryke_types::TestItem]) {}

        fn on_test_complete(&mut self, _result: &tryke_types::TestResult) {}

        fn on_run_complete(&mut self, _summary: &RunSummary) {}

        fn cleanup(&mut self) {
            self.cleanup_calls += 1;
        }
    }

    #[tokio::test]
    async fn interruption_takes_priority_and_cleans_up_reporter() -> Result<()> {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = run_interruptibly(ready(Ok::<_, anyhow::Error>(())), &cancellation).await;
        let mut reporter = CleanupReporter::default();

        assert!(resolve_interruptible(result, &mut reporter)?.is_none());
        assert_eq!(reporter.cleanup_calls, 1);
        Ok(())
    }

    #[tokio::test]
    async fn completion_does_not_clean_up_reporter() -> Result<()> {
        let cancellation = CancellationToken::new();
        let result = run_interruptibly(ready(Ok::<_, anyhow::Error>(42)), &cancellation).await;
        let mut reporter = CleanupReporter::default();

        assert_eq!(resolve_interruptible(result, &mut reporter)?, Some(42));
        assert_eq!(reporter.cleanup_calls, 0);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_collect_only_returns_interrupted() -> Result<()> {
        use std::ffi::OsStr;

        let fixture = tryke_testing::TestProject::with_files([(
            "test_a.py",
            "from tryke import test\n\n@test\ndef test_a():\n    pass\n",
        )])?;
        let cli = crate::cli::Cli::try_parse_from([
            OsStr::new("tryke"),
            OsStr::new("test"),
            OsStr::new("--root"),
            fixture.root().as_os_str(),
            OsStr::new("--collect-only"),
        ])?;
        let Some(crate::cli::Commands::Test(args)) = cli.command else {
            return Err(anyhow::anyhow!("Expected test command"));
        };
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let status = run_test_command(
            args,
            &cli.global,
            CommandOrigin::Explicit,
            LogConfig::from_env(LevelFilter::Off)?,
            cancellation,
        )
        .await?;
        assert_eq!(status, ExitStatus::Interrupted);
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_interrupts_blocking_discovery() -> Result<()> {
        let fixture = tryke_testing::TestProject::with_files([(
            "test_a.py",
            "from tryke import test\n\n@test\ndef test_a():\n    pass\n",
        )])?;
        let src_roots = fixture.project().src_roots();
        let discoverer = Discoverer::from_parts(fixture.root(), src_roots, &[], None);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
        let cancellation = CancellationToken::new();

        let discovery = with_discoverer(discoverer, move |discoverer| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            let tests = discoverer.rediscover();
            let _ = done_tx.send(());
            tests
        });
        let (result, entered) = tokio::join!(run_interruptibly(discovery, &cancellation), async {
            let entered = tokio::time::timeout(Duration::from_secs(10), entered_rx).await;
            cancellation.cancel();
            entered
        });

        let mut reporter = CleanupReporter::default();
        let resolved = resolve_interruptible(result, &mut reporter);
        let still_blocked = done_rx.try_recv().is_err();
        let _ = release_tx.send(());
        let completed = tokio::time::timeout(Duration::from_secs(10), done_rx).await;

        assert!(matches!(entered, Ok(Ok(()))), "closure entry observed");
        assert!(resolved?.is_none(), "discovery was interrupted");
        assert_eq!(reporter.cleanup_calls, 1);
        assert!(still_blocked, "interruption did not wait for discovery");
        assert!(
            matches!(completed, Ok(Ok(()))),
            "blocking discovery finished"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tryke_reporter::{JSONReporter, TextReporter};

    use super::*;

    #[test]
    fn collect_only_text_reports_discovered_tests() {
        let mut reporter = TextReporter::with_writer(Vec::new());
        let tests = tryke_discovery::discover().expect("current_dir");
        reporter.on_collect_complete(&tests);
        let out = String::from_utf8_lossy(&reporter.into_writer()).into_owned();
        for test in &tests {
            let display = test.display_name.as_deref().unwrap_or(&test.name);
            assert!(out.contains(display), "missing {display} in output");
        }
        assert!(out.contains("tests collected."));
    }

    #[test]
    fn collect_only_json_reports_discovered_tests() {
        let mut reporter = JSONReporter::with_writer(Vec::new());
        let tests = tryke_discovery::discover().expect("current_dir");
        reporter.on_collect_complete(&tests);
        let buf = reporter.into_writer();
        let out = String::from_utf8_lossy(&buf);
        let value: serde_json::Value = serde_json::from_str(out.trim()).expect("valid json");
        assert_eq!(value["event"], "collect_complete");
        assert!(value["tests"].is_array());
    }
}

#[cfg(test)]
mod watch_tests {
    use std::{io, path::PathBuf};

    use tryke_reporter::TextReporter;
    use tryke_testing::{TestProject, python_bin as test_python_bin};

    use super::*;

    #[tokio::test]
    async fn run_watch_cycle_absorbs_test_failures() -> io::Result<()> {
        let python_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python")
            .canonicalize()
            .expect("python/ dir must exist");
        let fixture = TestProject::with_files([(
            "test_fail.py",
            "from tryke import test, expect\n\n@test\ndef test_bad():\n    expect(1 + 1).to_equal(3)\n",
        )])?;
        let project = fixture.project();
        let tests = Discoverer::new(&project)
            .discover(DiscoveryOptions::default())
            .tests;
        let mut reporter = TextReporter::with_writer(Vec::new());
        let python_path = [fixture.root().to_path_buf(), python_dir];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            Some(&python_path),
            LevelFilter::Off,
            false,
        )
        .await;
        // Returns () — the important behavior is that it does NOT propagate the
        // underlying `report_cycle` Err that `tryke test` relies on for exit code.
        run_watch_cycle(
            &mut reporter,
            tests,
            &[],
            &pool,
            None,
            DistMode::Test,
            None,
            &mut SchedulingHistory::default(),
        )
        .await;
        pool.shutdown().await.expect("shut down worker pool");
        Ok(())
    }

    /// Reporter that just tallies how many runs / tests it saw, so the
    /// `run_now` gating can be asserted without parsing reporter output.
    #[derive(Default)]
    struct CountingReporter {
        run_starts: usize,
        test_completes: usize,
        run_completes: usize,
    }

    impl Reporter for CountingReporter {
        fn on_run_start(&mut self, _tests: &[tryke_types::TestItem]) {
            self.run_starts += 1;
        }
        fn on_test_complete(&mut self, _result: &tryke_types::TestResult) {
            self.test_completes += 1;
        }
        fn on_run_complete(&mut self, _summary: &tryke_types::RunSummary) {
            self.run_completes += 1;
        }
    }

    async fn run_initial_cycle_for_test(run_now: bool) -> io::Result<CountingReporter> {
        let python_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python")
            .canonicalize()
            .expect("python/ dir must exist");
        let fixture = TestProject::with_files([(
            "test_ok.py",
            "from tryke import test, expect\n\n@test\ndef test_ok():\n    expect(1).to_equal(1)\n",
        )])?;
        let src_roots = fixture.project().src_roots();
        let discoverer = Discoverer::from_parts(fixture.root(), src_roots, &[], None);
        let test_filter = TestFilter::from_args(&[], None, None).expect("filter");
        let python_path = [fixture.root().to_path_buf(), python_dir];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            Some(&python_path),
            LevelFilter::Off,
            false,
        )
        .await;
        let mut reporter = CountingReporter::default();
        let result = run_initial_cycle(
            &mut reporter,
            discoverer,
            &test_filter,
            &pool,
            None,
            DistMode::Test,
            run_now,
            &mut SchedulingHistory::default(),
        )
        .await;
        pool.shutdown().await.expect("shut down worker pool");
        result.map_err(io::Error::other)?;
        Ok(reporter)
    }

    fn test_names<'a>(tests: impl IntoIterator<Item = &'a tryke_types::TestItem>) -> Vec<&'a str> {
        let mut names: Vec<_> = tests.into_iter().map(|test| test.name.as_str()).collect();
        names.sort_unstable();
        names
    }

    #[tokio::test]
    async fn watch_discovery_preserves_state_across_changes() -> Result<()> {
        let fixture = TestProject::with_files([
            (
                "test_a.py",
                "from tryke import test\n\n@test\ndef test_a():\n    pass\n",
            ),
            (
                "test_b.py",
                "from tryke import fixture, test\n\n@fixture\ndef setup():\n    pass\n\n@test\ndef test_b():\n    pass\n",
            ),
        ])?;
        let src_roots = fixture.project().src_roots();
        let discoverer = Discoverer::from_parts(fixture.root(), src_roots, &[], None);

        let (discoverer, initial) = with_discoverer(discoverer, Discoverer::rediscover).await?;
        assert_eq!(test_names(&initial), ["test_a", "test_b"]);
        let hooks_before = discoverer.hooks();
        assert_eq!(
            hooks_before
                .iter()
                .map(|hook| hook.name.as_str())
                .collect::<Vec<_>>(),
            ["setup"]
        );
        let cached_b = initial
            .iter()
            .find(|test| test.name == "test_b")
            .cloned()
            .expect("test_b discovered");

        let changed = fixture.root().join("test_a.py");
        std::fs::write(
            &changed,
            "from tryke import test\n\n@test\ndef test_a_renamed():\n    pass\n",
        )?;
        let (discoverer, impact) = with_discoverer(discoverer, move |discoverer| {
            discoverer.apply_changes(&[changed])
        })
        .await?;

        assert_eq!(test_names(&impact.affected_tests), ["test_a_renamed"]);
        let all = discoverer.tests();
        assert_eq!(test_names(&all), ["test_a_renamed", "test_b"]);
        assert!(all.contains(&cached_b), "unchanged test stays cached");
        assert_eq!(discoverer.hooks(), hooks_before);
        Ok(())
    }

    #[tokio::test]
    async fn run_initial_cycle_skips_tests_when_run_now_is_false() -> io::Result<()> {
        let reporter = run_initial_cycle_for_test(false).await?;
        assert_eq!(reporter.run_starts, 0, "no run should fire on idle startup");
        assert_eq!(reporter.test_completes, 0);
        assert_eq!(reporter.run_completes, 0);
        Ok(())
    }

    #[tokio::test]
    async fn run_initial_cycle_runs_tests_when_run_now_is_true() -> io::Result<()> {
        let reporter = run_initial_cycle_for_test(true).await?;
        assert_eq!(reporter.run_starts, 1, "exactly one initial run expected");
        assert_eq!(reporter.test_completes, 1);
        assert_eq!(reporter.run_completes, 1);
        Ok(())
    }

    #[test]
    fn watch_keys_map_to_actions() {
        assert_eq!(watch_key_action(Key::Char('q')), WatchKeyAction::Quit);
        assert_eq!(watch_key_action(Key::Char('Q')), WatchKeyAction::Quit);
        assert_eq!(watch_key_action(Key::Escape), WatchKeyAction::Quit);
        assert_eq!(watch_key_action(Key::Enter), WatchKeyAction::RunAll);
        assert_eq!(
            watch_key_action(Key::Char('c')),
            WatchKeyAction::ClearResults
        );
        assert_eq!(
            watch_key_action(Key::Char('C')),
            WatchKeyAction::ClearResults
        );
        assert_eq!(watch_key_action(Key::Char('x')), WatchKeyAction::Ignore);
    }
}

#[cfg(test)]
mod execution_tests {
    use std::{
        io,
        path::{Path, PathBuf},
    };
    use tryke_config::{Project, ProjectMetadata, TrykeOptions};
    use tryke_discovery::{Discoverer, DiscoveryOptions};
    use tryke_reporter::{
        DotReporter, JSONReporter, JUnitReporter, NextReporter, SugarReporter, TextReporter,
    };
    use tryke_testing::{TestProject, python_bin as test_python_bin, workspace_root};
    use tryke_types::{TestItem, TestResult, TestRunHistory};

    use super::*;

    fn configured_project(root: &std::path::Path) -> Project {
        let mut metadata = ProjectMetadata::new(root);
        metadata.apply_configuration_file();
        metadata.apply_cli_args(TrykeOptions {
            python: Some(test_python_bin()),
            ..TrykeOptions::default()
        });
        Project::from_metadata(metadata)
    }

    fn discover_project(
        project: &Project,
        options: DiscoveryOptions<'_>,
    ) -> Vec<tryke_types::TestItem> {
        Discoverer::new(project).discover(options).tests
    }

    async fn run_cycle(
        reporter: &mut dyn Reporter,
        discoverer: &mut Discoverer,
        pool: &WorkerPool,
    ) -> anyhow::Result<RunSummary> {
        report_cycle(
            reporter,
            discoverer.rediscover(),
            &[],
            pool,
            None,
            DistMode::Test,
            None,
            None,
            &mut SchedulingHistory::default(),
            &HashSet::new(),
        )
        .await
    }

    /// Smoke-test a reporter against the full `run_tests` pipeline using an
    /// empty project. Exercises pool init/teardown and the reporter's
    /// run_start/run_summary callbacks without doing real work. Snapshot
    /// tests in `tests/snapshots.rs` cover per-test rendering.
    async fn smoke_run_tests(reporter: &mut dyn Reporter) -> io::Result<()> {
        let fixture = TestProject::new()?;
        let project = configured_project(fixture.root());
        let tests = discover_project(&project, DiscoveryOptions::default());
        let cancellation = CancellationToken::new();
        let _ = run_tests(
            reporter,
            &project,
            LevelFilter::Off,
            tests,
            &[],
            None,
            1,
            DistMode::Test,
            false,
            None,
            None,
            &cancellation,
            SchedulingHistory::default(),
            &HashSet::new(),
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn test_command_text() -> io::Result<()> {
        let mut reporter = TextReporter::with_writer(Vec::new());
        smoke_run_tests(&mut reporter).await
    }

    #[tokio::test]
    async fn test_command_json() -> io::Result<()> {
        let mut reporter = JSONReporter::with_writer(Vec::new());
        smoke_run_tests(&mut reporter).await
    }

    #[tokio::test]
    async fn test_command_dot() -> io::Result<()> {
        let mut reporter = DotReporter::with_writer(Vec::new());
        smoke_run_tests(&mut reporter).await
    }

    #[tokio::test]
    async fn test_command_junit() -> io::Result<()> {
        let mut reporter = JUnitReporter::with_writer(Vec::new());
        smoke_run_tests(&mut reporter).await
    }

    #[tokio::test]
    async fn test_command_next() -> io::Result<()> {
        let mut reporter = NextReporter::with_writer(Vec::new());
        smoke_run_tests(&mut reporter).await
    }

    #[tokio::test]
    async fn test_command_sugar() -> io::Result<()> {
        let mut reporter = SugarReporter::with_writer(Vec::new());
        smoke_run_tests(&mut reporter).await
    }

    #[tokio::test]
    async fn run_cycle_runs_without_error() -> io::Result<()> {
        let python_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python")
            .canonicalize()
            .expect("python/ dir must exist");
        let fixture = TestProject::with_files([(
            "test_x.py",
            "from tryke import test\n\n@test\ndef test_x(): pass\n",
        )])?;
        let src_roots = tryke_config::DiscoveryConfig::default().src_roots(fixture.root());
        let mut discoverer = Discoverer::from_parts(fixture.root(), src_roots, &[], None);
        let mut reporter = TextReporter::new();
        let python_path = [fixture.root().to_path_buf(), python_dir];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            Some(&python_path),
            LevelFilter::Off,
            false,
        )
        .await;
        assert!(
            run_cycle(&mut reporter, &mut discoverer, &pool)
                .await
                .is_ok()
        );
        pool.shutdown().await.expect("shut down worker pool");
        Ok(())
    }

    #[tokio::test]
    async fn run_cycle_with_json_reporter() -> io::Result<()> {
        let fixture = TestProject::new()?;
        let src_roots = tryke_config::DiscoveryConfig::default().src_roots(fixture.root());
        let mut discoverer = Discoverer::from_parts(fixture.root(), src_roots, &[], None);
        let mut reporter = JSONReporter::with_writer(Vec::new());
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            None,
            LevelFilter::Off,
            false,
        )
        .await;
        assert!(
            run_cycle(&mut reporter, &mut discoverer, &pool)
                .await
                .is_ok()
        );
        pool.shutdown().await.expect("shut down worker pool");
        Ok(())
    }

    #[tokio::test]
    async fn run_changed_test_without_git_runs_all() -> io::Result<()> {
        let fixture = TestProject::new()?;
        let mut reporter = TextReporter::new();
        // Non-git directory means changed discovery falls back to all tests.
        let project = configured_project(fixture.root());
        let tests = discover_project(
            &project,
            DiscoveryOptions {
                changed: true,
                ..DiscoveryOptions::default()
            },
        );
        let cancellation = CancellationToken::new();
        assert!(
            run_tests(
                &mut reporter,
                &project,
                LevelFilter::Off,
                tests,
                &[],
                None,
                1,
                DistMode::Test,
                false,
                None,
                None,
                &cancellation,
                SchedulingHistory::default(),
                &HashSet::new(),
            )
            .await
            .is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn maxfail_still_runs_scope_fixture_teardown() -> anyhow::Result<()> {
        // The slow second test keeps the unit busy when maxfail is reached,
        // so stopping the run must not kill the worker before teardown.
        let fixture = TestProject::with_files([(
            "test_scope.py",
            "\
import time
from pathlib import Path
from typing import Annotated

from tryke import Depends, expect, fixture, test

@fixture(per=\"scope\")
def resource():
    yield \"ready\"
    Path(__file__).with_name(\"torn-down\").write_text(\"\")

@test
def test_fails(value: Annotated[str, Depends(resource)]):
    expect(value).to_equal(\"missing\")

@test
def test_slow(value: Annotated[str, Depends(resource)]):
    time.sleep(1)
",
        )])?;
        let project = configured_project(fixture.root());
        let mut discoverer = Discoverer::new(&project);
        let tests = discoverer.rediscover();
        let hooks = discoverer.hooks();
        let mut reporter = TextReporter::with_writer(Vec::new());

        let result = run_tests(
            &mut reporter,
            &project,
            LevelFilter::Off,
            tests,
            &hooks,
            Some(1),
            1,
            DistMode::Test,
            false,
            None,
            None,
            &CancellationToken::new(),
            SchedulingHistory::default(),
            &HashSet::new(),
        )
        .await?;
        let Interruptible::Completed(summary) = result else {
            anyhow::bail!("run was not cancelled, so it must complete");
        };

        assert_eq!(summary.failed, 1);
        assert!(
            fixture.root().join("torn-down").exists(),
            "maxfail must let the started unit finish its fixture teardown",
        );
        Ok(())
    }

    #[tokio::test]
    async fn integration_python_worker_runs_tests() -> io::Result<()> {
        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("workspace root");
        let python_dir = workspace_root.join("python");

        let fixture = TestProject::with_files([(
            "test_example.py",
            "\
from tryke import test, expect

@test
def test_passing():
    expect(1 + 1).to_equal(2)

@test
def test_failing():
    expect(1 + 1).to_equal(3)
",
        )])?;

        let project = configured_project(fixture.root());
        let tests = discover_project(&project, DiscoveryOptions::default());
        assert_eq!(tests.len(), 2);

        let python_path = [fixture.root().to_path_buf(), python_dir];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            Some(&python_path),
            LevelFilter::Off,
            true,
        )
        .await;
        let units = plan_work_units(tests, &[], DistMode::Test, ScheduleOptions::default()).units;
        let mut results: Vec<_> = pool.submit(units).expect("submit work").collect().await;
        results.sort_by(|a, b| a.test.name.cmp(&b.test.name));

        assert_eq!(results.len(), 2);
        assert!(
            matches!(results[0].outcome, TestOutcome::Failed { .. }),
            "test_failing should fail, got {:?}",
            results[0].outcome
        );
        assert!(
            matches!(results[1].outcome, TestOutcome::Passed),
            "test_passing should pass, got {:?}",
            results[1].outcome
        );
        for r in &results {
            assert!(
                !matches!(r.outcome, TestOutcome::Error { .. }),
                "unexpected worker error: {:?}",
                r.outcome
            );
        }

        pool.shutdown().await.expect("shut down worker pool");
        Ok(())
    }

    #[tokio::test]
    async fn report_cycle_returns_ok_when_all_pass() -> io::Result<()> {
        let python_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python")
            .canonicalize()
            .expect("python/ dir must exist");
        let fixture = TestProject::with_files([(
            "test_pass.py",
            "from tryke import test, expect\n\n@test\ndef test_ok():\n    expect(1 + 1).to_equal(2)\n",
        )])?;
        let project = configured_project(fixture.root());
        let tests = discover_project(&project, DiscoveryOptions::default());
        let mut reporter = TextReporter::with_writer(Vec::new());
        let python_path = [fixture.root().to_path_buf(), python_dir];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            Some(&python_path),
            LevelFilter::Off,
            false,
        )
        .await;
        let result = report_cycle(
            &mut reporter,
            tests,
            &[],
            &pool,
            None,
            DistMode::Test,
            None,
            None,
            &mut SchedulingHistory::default(),
            &HashSet::new(),
        )
        .await;
        assert!(
            result.is_ok(),
            "expected Ok when all tests pass, got {result:?}"
        );
        pool.shutdown().await.expect("shut down worker pool");
        Ok(())
    }

    #[tokio::test]
    async fn report_cycle_summary_reports_failures() -> io::Result<()> {
        let python_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python")
            .canonicalize()
            .expect("python/ dir must exist");
        let fixture = TestProject::with_files([(
            "test_fail.py",
            "from tryke import test, expect\n\n@test\ndef test_bad():\n    expect(1 + 1).to_equal(3)\n",
        )])?;
        let project = configured_project(fixture.root());
        let tests = discover_project(&project, DiscoveryOptions::default());
        let mut reporter = TextReporter::with_writer(Vec::new());
        let python_path = [fixture.root().to_path_buf(), python_dir];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            fixture.root(),
            Some(&python_path),
            LevelFilter::Off,
            false,
        )
        .await;
        let summary = report_cycle(
            &mut reporter,
            tests,
            &[],
            &pool,
            None,
            DistMode::Test,
            None,
            None,
            &mut SchedulingHistory::default(),
            &HashSet::new(),
        )
        .await
        .expect("report_cycle should not error on test failures");
        assert_eq!(summary.failed, 1, "expected one failed test");
        assert_eq!(summary.passed, 0);
        pool.shutdown().await.expect("shut down worker pool");
        Ok(())
    }

    // --- Scheduling history ---

    /// Python test bodies that append their own name to `order.txt`, so
    /// execution order is observed directly instead of via reporter order.
    fn recording_tests(names: &[&str]) -> String {
        let header = "from pathlib import Path\n\nfrom tryke import test\n\n\n\
                      def record(name):\n    \
                      with Path(__file__).with_name(\"order.txt\").open(\"a\") as order:\n        \
                      order.write(name + \"\\n\")\n";
        let tests: String = names
            .iter()
            .map(|name| format!("\n\n@test\ndef {name}():\n    record(\"{name}\")\n"))
            .collect();
        format!("{header}{tests}")
    }

    fn execution_order(root: &Path) -> Vec<String> {
        std::fs::read_to_string(root.join("order.txt"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn find_test(tests: &[TestItem], name: &str) -> anyhow::Result<TestItem> {
        tests
            .iter()
            .find(|test| test.name == name)
            .cloned()
            .with_context(|| format!("{name} was not discovered"))
    }

    fn history_result(test: &TestItem, failed: bool, duration: Duration) -> TestResult {
        let outcome = if failed {
            TestOutcome::Failed {
                message: "seeded failure".into(),
                traceback: None,
                assertions: Vec::new(),
                executed_lines: Vec::new(),
            }
        } else {
            TestOutcome::Passed
        };
        TestResult {
            test: test.clone(),
            outcome,
            duration,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn seed_history(discoverer: &Discoverer, records: &[TestResult]) -> anyhow::Result<()> {
        let mut history = discoverer.load_scheduling_history();
        for record in records {
            history.record(record);
        }
        history.save()?;
        Ok(())
    }

    fn passed_count(results: &[TestResult]) -> usize {
        results
            .iter()
            .filter(|result| matches!(result.outcome, TestOutcome::Passed))
            .count()
    }

    #[derive(Default)]
    struct RecordingReporter {
        results: Vec<TestResult>,
    }

    impl Reporter for RecordingReporter {
        fn on_run_start(&mut self, _tests: &[TestItem]) {}

        fn on_test_complete(&mut self, result: &TestResult) {
            self.results.push(result.clone());
        }

        fn on_run_complete(&mut self, _summary: &RunSummary) {}
    }

    /// Cancels the run as soon as the first result is reported.
    struct CancelOnFirstResult {
        cancellation: CancellationToken,
        results: Vec<TestResult>,
    }

    impl Reporter for CancelOnFirstResult {
        fn on_run_start(&mut self, _tests: &[TestItem]) {}

        fn on_test_complete(&mut self, result: &TestResult) {
            self.results.push(result.clone());
            self.cancellation.cancel();
        }

        fn on_run_complete(&mut self, _summary: &RunSummary) {}
    }

    /// The gated test cannot finish while `gate` is absent, so a cancelled
    /// run deterministically has exactly one received result.
    const GATED_TEST: &str = "import time\nfrom pathlib import Path\n\nfrom tryke import test\n\n\n\
                              @test\ndef test_gated():\n    \
                              gate = Path(__file__).with_name(\"gate\")\n    \
                              deadline = time.monotonic() + 60\n    \
                              while not gate.exists():\n        \
                              if time.monotonic() > deadline:\n            \
                              raise AssertionError(\"gate never opened\")\n        \
                              time.sleep(0.01)\n";

    struct GateFixture {
        fixture: TestProject,
        project: Project,
        first: TestItem,
        gated: TestItem,
        gated_record: TestRunHistory,
    }

    impl GateFixture {
        fn new() -> anyhow::Result<Self> {
            let fixture = TestProject::with_files([
                (
                    "test_first.py",
                    "from tryke import test\n\n\n@test\ndef test_first():\n    pass\n",
                ),
                ("test_gated.py", GATED_TEST),
            ])?;
            let project = configured_project(fixture.root());
            let tests = Discoverer::new(&project).rediscover();
            let first = find_test(&tests, "test_first")?;
            let gated = find_test(&tests, "test_gated")?;
            // A historical failure makes the scheduler pick `test_first` first.
            seed_history(
                &Discoverer::new(&project),
                &[
                    history_result(&first, true, Duration::from_millis(10)),
                    history_result(&gated, false, Duration::from_millis(500)),
                ],
            )?;
            let gated_record = Discoverer::new(&project)
                .load_scheduling_history()
                .entries()
                .get(&gated.id())
                .copied()
                .context("seeded gated record")?;
            Ok(Self {
                fixture,
                project,
                first,
                gated,
                gated_record,
            })
        }

        fn open_gate(&self) -> io::Result<()> {
            std::fs::write(self.fixture.root().join("gate"), "")
        }

        fn assert_saved_received_only(&self, results: &[TestResult]) -> anyhow::Result<()> {
            let [received] = results else {
                anyhow::bail!(
                    "expected exactly one received result, got {}",
                    results.len()
                );
            };
            assert_eq!(received.test.id(), self.first.id());
            assert!(matches!(received.outcome, TestOutcome::Passed));
            let saved = Discoverer::new(&self.project).load_scheduling_history();
            assert_eq!(
                saved.entries().get(&self.first.id()),
                Some(&TestRunHistory {
                    failed: false,
                    duration: Some(received.duration),
                })
            );
            assert_eq!(
                saved.entries().get(&self.gated.id()),
                Some(&self.gated_record)
            );
            Ok(())
        }
    }

    fn git(root: &Path, args: &[&str]) -> anyhow::Result<()> {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .status()?;
        anyhow::ensure!(status.success(), "git {args:?} failed: {status}");
        Ok(())
    }

    #[tokio::test]
    async fn scheduling_cli_uses_persisted_history() -> anyhow::Result<()> {
        let fixture = TestProject::with_files([(
            "test_order.py",
            recording_tests(&["test_slow", "test_failed", "test_unknown", "test_fast"]),
        )])?;
        let project = configured_project(fixture.root());
        let tests = Discoverer::new(&project).rediscover();
        let slow = find_test(&tests, "test_slow")?;
        let failed = find_test(&tests, "test_failed")?;
        let fast = find_test(&tests, "test_fast")?;
        seed_history(
            &Discoverer::new(&project),
            &[
                history_result(&slow, false, Duration::from_millis(900)),
                history_result(&failed, true, Duration::from_millis(10)),
                history_result(&fast, false, Duration::from_millis(100)),
            ],
        )?;
        let history = Discoverer::new(&project).load_scheduling_history();
        let mut reporter = RecordingReporter::default();

        let result = run_tests(
            &mut reporter,
            &project,
            LevelFilter::Off,
            tests,
            &[],
            None,
            1,
            DistMode::Test,
            false,
            None,
            None,
            &CancellationToken::new(),
            history,
            &HashSet::new(),
        )
        .await?;
        let Interruptible::Completed(summary) = result else {
            anyhow::bail!("run was not cancelled, so it must complete");
        };

        assert_eq!((summary.passed, summary.failed, summary.errors), (4, 0, 0));
        assert_eq!(
            execution_order(fixture.root()),
            ["test_failed", "test_unknown", "test_slow", "test_fast"]
        );
        let saved = Discoverer::new(&project).load_scheduling_history();
        assert_eq!(reporter.results.len(), 4);
        for received in &reporter.results {
            assert_eq!(
                saved.entries().get(&received.test.id()),
                Some(&TestRunHistory {
                    failed: false,
                    duration: Some(received.duration),
                })
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn scheduling_changed_first_precedes_failure() -> anyhow::Result<()> {
        let fixture = TestProject::with_files([
            ("test_affected.py", recording_tests(&["test_affected_fast"])),
            (
                "test_unaffected.py",
                recording_tests(&["test_unaffected_failed"]),
            ),
        ])?;
        let root = fixture.root();
        git(root, &["init", "-q"])?;
        git(root, &["config", "user.email", "tryke@example.com"])?;
        git(root, &["config", "user.name", "Tryke Tests"])?;
        git(root, &["config", "commit.gpgsign", "false"])?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-q", "-m", "initial"])?;
        let affected_source = format!("{}\n# changed\n", recording_tests(&["test_affected_fast"]));
        fixture.write("test_affected.py", affected_source)?;

        let project = configured_project(root);
        let selection = Discoverer::new(&project).discover(DiscoveryOptions {
            changed_first: true,
            ..Default::default()
        });
        let affected = find_test(&selection.tests, "test_affected_fast")?;
        let unaffected = find_test(&selection.tests, "test_unaffected_failed")?;
        assert_eq!(selection.priority_ids, HashSet::from([affected.id()]));
        seed_history(
            &Discoverer::new(&project),
            &[
                history_result(&affected, false, Duration::from_millis(1)),
                history_result(&unaffected, true, Duration::from_millis(10)),
            ],
        )?;
        let history = Discoverer::new(&project).load_scheduling_history();

        let result = run_tests(
            &mut RecordingReporter::default(),
            &project,
            LevelFilter::Off,
            selection.tests,
            &selection.hooks,
            None,
            1,
            DistMode::Test,
            false,
            None,
            None,
            &CancellationToken::new(),
            history,
            &selection.priority_ids,
        )
        .await?;
        let Interruptible::Completed(summary) = result else {
            anyhow::bail!("run was not cancelled, so it must complete");
        };

        assert_eq!((summary.passed, summary.failed, summary.errors), (2, 0, 0));
        assert_eq!(
            execution_order(root),
            ["test_affected_fast", "test_unaffected_failed"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn scheduling_watch_relearns_failures() -> anyhow::Result<()> {
        let fixture =
            TestProject::with_files([("test_watch.py", recording_tests(&["test_a", "test_b"]))])?;
        let root = fixture.root();
        let project = configured_project(root);
        let mut discoverer = Discoverer::new(&project);
        let tests = discoverer.rediscover();
        let a = find_test(&tests, "test_a")?;
        let b = find_test(&tests, "test_b")?;
        seed_history(
            &discoverer,
            &[
                history_result(&a, false, Duration::from_millis(900)),
                history_result(&b, true, Duration::from_millis(10)),
            ],
        )?;
        let mut history = discoverer.load_scheduling_history();
        let python_path = [root.to_path_buf(), workspace_root().join("python")];
        let pool = WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            root,
            Some(&python_path),
            LevelFilter::Off,
            false,
        )
        .await;

        let mut first_cycle = RecordingReporter::default();
        run_watch_cycle(
            &mut first_cycle,
            tests.clone(),
            &[],
            &pool,
            None,
            DistMode::Test,
            None,
            &mut history,
        )
        .await;
        assert_eq!(execution_order(root), ["test_b", "test_a"]);
        assert_eq!(first_cycle.results.len(), 2);
        assert_eq!(passed_count(&first_cycle.results), 2);
        let learned_b = history.entries().get(&b.id()).copied();
        assert!(learned_b.is_some_and(|record| !record.failed));
        let saved = discoverer.load_scheduling_history();
        assert_eq!(saved.entries().get(&b.id()).copied(), learned_b);

        history.record(&history_result(&a, false, Duration::MAX));
        assert_eq!(history.entries().get(&b.id()).copied(), learned_b);
        std::fs::remove_file(root.join("order.txt"))?;

        let mut second_cycle = RecordingReporter::default();
        run_watch_cycle(
            &mut second_cycle,
            tests,
            &[],
            &pool,
            None,
            DistMode::Test,
            None,
            &mut history,
        )
        .await;
        assert_eq!(execution_order(root), ["test_a", "test_b"]);
        assert_eq!(second_cycle.results.len(), 2);
        assert_eq!(passed_count(&second_cycle.results), 2);

        pool.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scheduling_cli_interruption_saves_received_results() -> anyhow::Result<()> {
        let gate = GateFixture::new()?;
        let tests = Discoverer::new(&gate.project).rediscover();
        let history = Discoverer::new(&gate.project).load_scheduling_history();
        let cancellation = CancellationToken::new();
        let mut reporter = CancelOnFirstResult {
            cancellation: cancellation.clone(),
            results: Vec::new(),
        };

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_tests(
                &mut reporter,
                &gate.project,
                LevelFilter::Off,
                tests,
                &[],
                None,
                1,
                DistMode::Test,
                false,
                None,
                None,
                &cancellation,
                history,
                &HashSet::new(),
            ),
        )
        .await;
        gate.open_gate()?;

        let result = result.context("run_tests did not return after cancellation")??;
        assert!(matches!(result, Interruptible::Interrupted));
        gate.assert_saved_received_only(&reporter.results)
    }

    #[tokio::test]
    async fn scheduling_watch_interruption_saves_received_results() -> anyhow::Result<()> {
        let gate = GateFixture::new()?;
        let test_filter =
            TestFilter::from_args(&[], None, None).map_err(|error| anyhow::anyhow!(error))?;
        let cancellation = CancellationToken::new();
        let mut reporter = CancelOnFirstResult {
            cancellation: cancellation.clone(),
            results: Vec::new(),
        };

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_watch(
                &mut reporter,
                &gate.project,
                LevelFilter::Off,
                &test_filter,
                None,
                1,
                DistMode::Test,
                false,
                true,
                &cancellation,
            ),
        )
        .await;
        gate.open_gate()?;

        let result = result.context("run_watch did not return after cancellation")??;
        assert!(matches!(result, Interruptible::Interrupted));
        gate.assert_saved_received_only(&reporter.results)
    }
}
