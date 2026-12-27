use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    error::Error,
    fmt,
    path::PathBuf,
    sync::{Arc, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use bytes::Bytes;
use log::debug;
use serde::Serialize;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    sync::{Mutex, mpsc},
};
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tryke_discovery::SchedulingHistory;
use tryke_runner::protocol::DebuggerAddress;
use tryke_runner::{DistMode, ScheduleOptions, WorkerPool, WorkerRun, plan_work_units};
use tryke_types::filter::TestFilter;
use tryke_types::{HookItem, RunSummary, TestItem, TestOutcome};

use crate::protocol::{
    CancelParams, CancelResponse, Capabilities, DEBUGGER_FAILED, DebugAdapter, DebugReadyParams,
    DidChangeParams, DiscoverCompleteParams, ErrorResponse, INVALID_PARAMS, INVALID_REQUEST,
    InitializeResponse, METHOD_NOT_FOUND, Notification, NotificationMethod, PARSE_ERROR, Request,
    RequestMethod, Response, RunCompleteParams, RunParams, RunResponse, RunStartParams,
    TestCompleteParams,
};

pub(crate) struct RunRequest {
    id: Value,
    params: RunParams,
    filter: TestFilter,
    active: ActiveRun,
}

struct RunState {
    cancel: CancellationToken,
    debug: bool,
}

/// The queued and running runs, by run ID.
#[derive(Clone, Default)]
pub(crate) struct ActiveRuns(Arc<std::sync::Mutex<HashMap<String, RunState>>>);

impl ActiveRuns {
    /// Registers a run, or returns `None` if its ID is already in use.
    fn register(&self, run_id: &str, debug: bool) -> Option<ActiveRun> {
        let mut runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Entry::Vacant(entry) = runs.entry(run_id.to_owned()) else {
            return None;
        };
        let cancel = CancellationToken::new();
        entry.insert(RunState {
            cancel: cancel.clone(),
            debug,
        });
        Some(ActiveRun {
            run_id: run_id.to_owned(),
            cancel,
            runs: self.clone(),
        })
    }

    /// Requests cancellation and returns whether the run was active.
    fn cancel(&self, run_id: &str) -> bool {
        let runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        runs.get(run_id).map(|run| run.cancel.cancel()).is_some()
    }

    /// Cancels every debug run, because nobody is left to attach or resume.
    fn cancel_debug_runs(&self) {
        let runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for run in runs.values().filter(|run| run.debug) {
            run.cancel.cancel();
        }
    }
}

/// Keeps a run cancellable by ID until it is dropped.
struct ActiveRun {
    run_id: String,
    cancel: CancellationToken,
    runs: ActiveRuns,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        let mut runs = self.runs.0.lock().unwrap_or_else(PoisonError::into_inner);
        runs.remove(&self.run_id);
    }
}

/// Owns the worker pool and executes queued runs in arrival order.
pub(crate) struct RunDispatcher {
    discoverer: Arc<tokio::sync::Mutex<tryke_discovery::Discoverer>>,
    worker_pool: WorkerPool,
    outbound_tx: mpsc::Sender<Bytes>,
    run_rx: mpsc::Receiver<RunRequest>,
    cancellation: CancellationToken,
    /// Scheduling history owned by the serial run owner for the session.
    history: SchedulingHistory,
}

impl RunDispatcher {
    pub(crate) fn new(
        discoverer: Arc<tokio::sync::Mutex<tryke_discovery::Discoverer>>,
        worker_pool: WorkerPool,
        outbound_tx: mpsc::Sender<Bytes>,
        run_rx: mpsc::Receiver<RunRequest>,
        cancellation: CancellationToken,
        history: SchedulingHistory,
    ) -> Self {
        Self {
            discoverer,
            worker_pool,
            outbound_tx,
            run_rx,
            cancellation,
            history,
        }
    }

    pub(crate) async fn run(mut self) -> anyhow::Result<()> {
        let mut dispatch_result = Ok(());

        loop {
            let request = tokio::select! {
                biased;
                () = self.cancellation.cancelled() => break,
                request = self.run_rx.recv() => {
                    let Some(request) = request else {
                        break;
                    };
                    request
                }
            };

            // Scoped so the execution's mutable history borrow ends before
            // the flush below.
            let result = {
                let execution = execute_run(
                    request.params,
                    &request.filter,
                    &self.discoverer,
                    &self.outbound_tx,
                    &self.worker_pool,
                    &mut self.history,
                    &request.active.cancel,
                );
                tokio::pin!(execution);

                tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => break,
                    result = &mut execution => result,
                }
            };
            save_scheduling_history(&mut self.history);
            // The client may reuse the run ID once it has the response.
            drop(request.active);

            let response = match result {
                Ok(RunOutcome::Finished(run)) => Response::new(request.id, run).into_json_line(),
                Ok(RunOutcome::DebuggerFailed(DebuggerFailed(error))) => {
                    let message = format!("Failed to start the debugger: {error:#}");
                    ErrorResponse::new(Some(request.id), DEBUGGER_FAILED, message).into_json_line()
                }
                Err(error) => {
                    dispatch_result = Err(error);
                    break;
                }
            };
            let response = response.context("Failed to serialize run response");

            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    dispatch_result = Err(error);
                    break;
                }
            };

            let send_result = tokio::select! {
                biased;
                () = self.cancellation.cancelled() => break,
                result = self.outbound_tx.send(response) => result,
            };

            if send_result.is_err() {
                dispatch_result = Err(anyhow::anyhow!(
                    "Outbound channel closed while sending run response"
                ));
                break;
            }
        }

        // Execution cancellation skips the per-run flush; keep received results.
        save_scheduling_history(&mut self.history);
        let shutdown_result = self.worker_pool.shutdown().await;

        combine_shutdown(dispatch_result, shutdown_result)
    }
}

/// History is advisory: a failed write must never change the run outcome.
fn save_scheduling_history(history: &mut SchedulingHistory) {
    if let Err(error) = history.save() {
        log::warn!("Failed to save scheduling history: {error}");
    }
}

fn combine_shutdown(
    result: anyhow::Result<()>,
    shutdown_result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match (result, shutdown_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(shutdown_error)) => Err(shutdown_error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(shutdown_error)) => Err(error.context(format!(
            "Worker pool shutdown also failed: {shutdown_error:#}"
        ))),
    }
}

/// Manages communication with a client over the given reader/writer.
pub(crate) struct ConnectionHandler<R, W> {
    /// Reader to read message off of.
    reader: R,

    /// Writer to write messages back to the client.
    writer: W,

    /// Test discoverer.
    discoverer: Arc<tokio::sync::Mutex<tryke_discovery::Discoverer>>,

    /// FIFO run queue.
    run_tx: mpsc::Sender<RunRequest>,

    /// Outbound message queue.
    ///
    /// Responses and asynchronous notifications share this queue.
    outbound_rx: mpsc::Receiver<Bytes>,
    outbound_tx: mpsc::Sender<Bytes>,

    /// Session-wide cancellation.
    cancellation: CancellationToken,
}

impl<R, W> ConnectionHandler<R, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    pub(crate) fn new(
        reader: R,
        writer: W,
        discoverer: Arc<tokio::sync::Mutex<tryke_discovery::Discoverer>>,
        outbound_rx: mpsc::Receiver<Bytes>,
        outbound_tx: mpsc::Sender<Bytes>,
        run_tx: mpsc::Sender<RunRequest>,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            reader,
            writer,
            discoverer,
            run_tx,
            outbound_rx,
            outbound_tx,
            cancellation,
        }
    }

    /// Runs the server protocol until the client closes its input, then
    /// finishes the runs it already queued.
    ///
    /// Requests arrive as newline-delimited JSON-RPC messages. Responses and
    /// asynchronous notifications share one outbound queue and one writer task.
    ///
    /// # Errors
    /// Returns an error if reading a request, serializing a message, or
    /// writing to the client fails.
    pub async fn run(self) -> anyhow::Result<()> {
        let Self {
            reader,
            writer,
            discoverer,
            run_tx,
            outbound_rx,
            outbound_tx,
            cancellation,
        } = self;

        let mut writer_task = tokio::spawn(async move {
            let mut writer = BufWriter::new(writer);
            let mut outbound_rx = outbound_rx;

            while let Some(bytes) = outbound_rx.recv().await {
                writer
                    .write_all(&bytes)
                    .await
                    .context("failed to write to client")?;
                writer.flush().await.context("failed to write to client")?;
            }

            Ok::<(), anyhow::Error>(())
        });

        let mut reader = BufReader::new(reader);
        // Bytes rather than a `String`: a message that is not valid UTF-8 needs
        // an error reply, while `read_line` would end the session.
        let mut line = Vec::new();
        let active_runs = ActiveRuns::default();

        let input_closed = loop {
            line.clear();

            let read_result = tokio::select! {
                biased;
                () = cancellation.cancelled() => break false,
                result = reader.read_until(b'\n', &mut line) => result,
                result = &mut writer_task => {
                    return result.context("outbound writer task failed")?;
                }
            };

            match read_result {
                // EOF is the client's normal shutdown signal.
                Ok(0) => break true,
                Ok(_) => {}
                Err(error) => {
                    // A read failure makes further output irrelevant.
                    writer_task.abort();
                    let _ = writer_task.await;
                    return Err(error.into());
                }
            }

            let request = handle_request(&line, &discoverer, &outbound_tx, &run_tx, &active_runs);
            tokio::pin!(request);

            let request_result = tokio::select! {
                biased;
                () = cancellation.cancelled() => break false,
                result = &mut request => result,
            };

            let response = match request_result {
                Ok(response) => response,
                Err(_) if outbound_tx.is_closed() => {
                    // The writer owns the useful transport error. Await it
                    // instead of returning the secondary channel error.
                    return writer_task.await.context("outbound writer task failed")?;
                }
                Err(error) => {
                    // Stop the writer before returning a request-processing
                    // error so it cannot outlive the connection.
                    writer_task.abort();
                    let _ = writer_task.await;
                    return Err(error);
                }
            };

            if let Some(bytes) = response {
                let send_result = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break false,
                    result = outbound_tx.send(bytes) => result,
                };
                if send_result.is_err() {
                    // A closed receiver means the writer has already stopped.
                    return writer_task.await.context("outbound writer task failed")?;
                }
            }
        };

        if input_closed {
            // A debug run waits for the client's debugger without a time limit,
            // so without the client it might never end.
            active_runs.cancel_debug_runs();
            // Closing input ends the session but does not withdraw other
            // runs. Dropping these senders lets the dispatcher drain its
            // queue; the writer then stops once every sender is gone, after
            // flushing what the remaining runs produced.
            drop(run_tx);
            drop(outbound_tx);
            let drained = tokio::select! {
                biased;
                () = cancellation.cancelled() => None,
                result = &mut writer_task => Some(result),
            };
            if let Some(result) = drained {
                return result.context("outbound writer task failed")?;
            }
        }

        writer_task.abort();

        match writer_task.await {
            Err(error) if error.is_cancelled() => Ok(()),
            result => result.context("outbound writer task failed")?,
        }
    }
}

#[derive(Debug)]
pub(crate) enum NotificationError {
    Serialize {
        method: NotificationMethod,
        source: serde_json::Error,
    },
    Closed {
        method: NotificationMethod,
    },
}

impl fmt::Display for NotificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serialize { method, source } => {
                write!(f, "failed to serialize {method} notification: {source}")
            }
            Self::Closed { method } => {
                write!(
                    f,
                    "outbound channel closed while sending {method} notification"
                )
            }
        }
    }
}

impl Error for NotificationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Serialize { source, .. } => Some(source),
            Self::Closed { .. } => None,
        }
    }
}

pub(crate) async fn send_notification<T: Serialize>(
    tx: &mpsc::Sender<Bytes>,
    method: NotificationMethod,
    params: T,
) -> Result<(), NotificationError> {
    let notification = Notification {
        jsonrpc: "2.0".to_string(),
        method,
        params,
    };
    let mut bytes = serde_json::to_vec(&notification)
        .map_err(|source| NotificationError::Serialize { method, source })?;
    bytes.push(b'\n');
    tx.send(Bytes::from(bytes))
        .await
        .map_err(|_| NotificationError::Closed { method })
}

/// Runs a synchronous discovery operation on Tokio's blocking pool.
///
/// The lock is acquired on the async side so waiting for it never occupies a
/// blocking thread. The owned guard moves into the blocking task and is
/// released when the operation finishes, before the caller sends anything.
pub(crate) async fn with_discoverer<T: Send + 'static>(
    discoverer: &Arc<Mutex<tryke_discovery::Discoverer>>,
    operation: impl FnOnce(&mut tryke_discovery::Discoverer) -> T + Send + 'static,
) -> anyhow::Result<T> {
    let mut guard = Arc::clone(discoverer).lock_owned().await;
    tokio::task::spawn_blocking(move || operation(&mut guard))
        .await
        .context("Discovery task failed")
}

pub(crate) async fn apply_change(
    discoverer: &Arc<Mutex<tryke_discovery::Discoverer>>,
    outbound_tx: &mpsc::Sender<Bytes>,
    paths: &[PathBuf],
) -> anyhow::Result<()> {
    if let Some(tests) = discover_change(discoverer, paths).await? {
        notify_change(outbound_tx, tests).await?;
    }
    Ok(())
}

/// Applies changed `paths` to discovery and returns the affected tests, or
/// `None` when no path was eligible for discovery.
pub(crate) async fn discover_change(
    discoverer: &Arc<Mutex<tryke_discovery::Discoverer>>,
    paths: &[PathBuf],
) -> anyhow::Result<Option<Vec<TestItem>>> {
    if paths.is_empty() {
        return Ok(None);
    }

    let paths = paths.to_vec();
    let impact = with_discoverer(discoverer, move |discoverer| {
        discoverer.apply_changes(&paths)
    })
    .await?;
    if impact.paths.is_empty() {
        debug!("Apply_change: no eligible paths");
        return Ok(None);
    }

    debug!(
        "Apply_change: {} affected modules, {} affected tests",
        impact.affected_modules.len(),
        impact.affected_tests.len(),
    );
    Ok(Some(impact.affected_tests))
}

/// Tells the client which tests a file change affected.
pub(crate) async fn notify_change(
    outbound_tx: &mpsc::Sender<Bytes>,
    tests: Vec<TestItem>,
) -> Result<(), NotificationError> {
    send_notification(
        outbound_tx,
        NotificationMethod::DiscoverComplete,
        DiscoverCompleteParams { tests },
    )
    .await
}

fn select_tests(
    ids: Option<&[String]>,
    filter: &TestFilter,
    all_tests: Vec<TestItem>,
) -> Vec<TestItem> {
    let tests = match ids {
        Some(ids) => all_tests
            .into_iter()
            .filter(|test| ids.contains(&test.id()))
            .collect(),
        None => all_tests,
    };
    filter.apply(tests)
}

/// Forwards results to the client and counts them in `summary`. Returns whether
/// the run was cancelled before every test finished.
async fn stream_results(
    stream: &mut WorkerRun,
    run_id: &str,
    outbound_tx: &mpsc::Sender<Bytes>,
    history: &mut SchedulingHistory,
    cancel: &CancellationToken,
    summary: &mut RunSummary,
) -> anyhow::Result<bool> {
    let mut cancelled = false;
    loop {
        let result = tokio::select! {
            biased;
            () = cancel.cancelled(), if !cancelled => {
                stream.abort();
                cancelled = true;
                continue;
            }
            result = stream.next() => result,
        };
        let Some(result) = result else {
            return Ok(cancelled);
        };
        history.record(&result);
        match &result.outcome {
            TestOutcome::Passed => summary.passed += 1,
            TestOutcome::Failed { .. } | TestOutcome::XPassed => summary.failed += 1,
            TestOutcome::Skipped { .. } => summary.skipped += 1,
            TestOutcome::Error { .. } => summary.errors += 1,
            TestOutcome::XFailed { .. } => summary.xfailed += 1,
            TestOutcome::Todo { .. } => summary.todo += 1,
        }
        send_notification(
            outbound_tx,
            NotificationMethod::TestComplete,
            TestCompleteParams {
                run_id: run_id.to_owned(),
                result: result.clone(),
            },
        )
        .await?;
    }
}

fn count_files(tests: &[TestItem]) -> usize {
    tests
        .iter()
        .filter_map(|test| test.file_path.as_ref())
        .collect::<HashSet<_>>()
        .len()
}

/// How an accepted run ended.
enum RunOutcome {
    Finished(RunResponse),
    DebuggerFailed(DebuggerFailed),
}

/// The debugger could not start, so no tests ran.
struct DebuggerFailed(anyhow::Error);

struct PreparedRun {
    selection: Selection,
    /// Set if this run needs a debugger. Other runs use the shared workers.
    debugger: Option<(WorkerPool, DebuggerAddress)>,
    cancelled: bool,
}

/// Selects the tests of a run and gets new processes ready for them.
async fn prepare_run(
    params: &RunParams,
    filter: &TestFilter,
    discoverer: &tokio::sync::Mutex<tryke_discovery::Discoverer>,
    pool: &WorkerPool,
    cancel: &CancellationToken,
) -> anyhow::Result<Result<PreparedRun, DebuggerFailed>> {
    let mut debugger = None;
    let (mut selection, cancelled) = if params.debug {
        // Selecting first avoids starting debugpy with nothing to debug. The
        // shared workers can stay as they are until the next normal run.
        let selection = select_run(discoverer, params, filter).await;
        let mut cancelled = cancel.is_cancelled();
        if !cancelled && !selection.tests.is_empty() {
            match cancel.run_until_cancelled(pool.spawn_debug()).await {
                Some(Ok(started)) => debugger = Some(started),
                Some(Err(error)) => return Ok(Err(DebuggerFailed(error))),
                None => cancelled = true,
            }
        }
        (selection, cancelled)
    } else {
        // Every server run must execute against current source. A worker that
        // cannot be restarted is still holding the previous interpreter, so fail
        // the run rather than reporting stale results as fresh ones.
        let restarted = cancel.run_until_cancelled(pool.restart_workers()).await;
        let cancelled = restarted.is_none();
        restarted
            .unwrap_or(Ok(()))
            .context("Failed to restart workers before run")?;
        (select_run(discoverer, params, filter).await, cancelled)
    };
    // A run cancelled before it started still reports itself, with no tests, so
    // clients see the same notifications for every accepted run.
    if cancelled {
        selection.tests.clear();
    }
    Ok(Ok(PreparedRun {
        selection,
        debugger,
        cancelled,
    }))
}

struct Selection {
    tests: Vec<TestItem>,
    hooks: Vec<HookItem>,
    duration: Duration,
}

async fn select_run(
    discoverer: &tokio::sync::Mutex<tryke_discovery::Discoverer>,
    params: &RunParams,
    filter: &TestFilter,
) -> Selection {
    let start = Instant::now();
    let (all_tests, hooks) = {
        let guard = discoverer.lock().await;
        (guard.tests(), guard.hooks())
    };
    let tests = select_tests(params.tests.as_deref(), filter, all_tests);
    Selection {
        tests,
        hooks,
        duration: start.elapsed(),
    }
}

/// The run already has its results, so a failed cleanup must not change them.
async fn stop_debug_pool(debug_pool: WorkerPool) {
    if let Err(error) = debug_pool.shutdown().await {
        log::warn!("Failed to stop the debug worker: {error:#}");
    }
}

async fn send_debug_ready(
    outbound_tx: &mpsc::Sender<Bytes>,
    run_id: &str,
    address: DebuggerAddress,
) -> Result<(), NotificationError> {
    let DebuggerAddress { host, port, pid } = address;
    send_notification(
        outbound_tx,
        NotificationMethod::DebugReady,
        DebugReadyParams {
            run_id: run_id.to_owned(),
            adapter: DebugAdapter::Debugpy,
            host,
            port,
            pid,
        },
    )
    .await
}

async fn execute_run(
    run_params: RunParams,
    filter: &TestFilter,
    discoverer: &tokio::sync::Mutex<tryke_discovery::Discoverer>,
    outbound_tx: &mpsc::Sender<Bytes>,
    pool: &WorkerPool,
    history: &mut SchedulingHistory,
    cancel: &CancellationToken,
) -> anyhow::Result<RunOutcome> {
    let run_id = run_params.run_id.clone();
    let prepared = prepare_run(&run_params, filter, discoverer, pool, cancel).await?;
    let PreparedRun {
        selection,
        debugger,
        mut cancelled,
    } = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Ok(RunOutcome::DebuggerFailed(error)),
    };
    let Selection {
        tests,
        hooks,
        duration: discovery_duration,
    } = selection;

    let file_count = count_files(&tests);

    let start_time = chrono::Local::now().format("%H:%M:%S").to_string();

    send_notification(
        outbound_tx,
        NotificationMethod::RunStart,
        RunStartParams {
            run_id: run_id.clone(),
            tests: tests.clone(),
        },
    )
    .await?;

    let debug_pool = match debugger {
        Some((debug_pool, address)) => {
            send_debug_ready(outbound_tx, &run_id, address).await?;
            Some(debug_pool)
        }
        None => None,
    };

    let test_start = Instant::now();
    // Server uses test-level distribution by default.
    let partition = plan_work_units(
        tests,
        &hooks,
        DistMode::Test,
        ScheduleOptions {
            history: Some(history.entries()),
            first: None,
        },
    );
    for warning in &partition.warnings {
        log::warn!("{}", warning.message);
    }
    // Time spent at a breakpoint would distort later schedules.
    let mut debug_history = SchedulingHistory::default();
    let history = if run_params.debug {
        &mut debug_history
    } else {
        history
    };
    let mut stream = debug_pool
        .as_ref()
        .unwrap_or(pool)
        .submit(partition.units)?;
    let mut summary = RunSummary::default();
    cancelled |= stream_results(
        &mut stream,
        &run_id,
        outbound_tx,
        history,
        cancel,
        &mut summary,
    )
    .await?;
    if let Some(debug_pool) = debug_pool {
        stop_debug_pool(debug_pool).await;
    }

    let test_duration = test_start.elapsed();
    let summary = RunSummary {
        duration: discovery_duration + test_duration,
        discovery_duration: Some(discovery_duration),
        test_duration: Some(test_duration),
        file_count,
        start_time: Some(start_time),
        ..summary
    };
    send_notification(
        outbound_tx,
        NotificationMethod::RunComplete,
        RunCompleteParams {
            run_id: run_id.clone(),
            summary: summary.clone(),
            cancelled,
        },
    )
    .await?;

    Ok(RunOutcome::Finished(RunResponse {
        run_id,
        summary,
        cancelled,
    }))
}

/// Processes one newline-delimited JSON-RPC request.
///
/// Every message gets a reply, even one that cannot be understood, so that a
/// client never waits for an answer that will not come. Blank lines are not
/// messages and are skipped.
///
/// # Errors
/// Returns an error if an outbound message cannot be serialized or queued.
pub(crate) async fn handle_request(
    line: &[u8],
    discoverer: &Arc<Mutex<tryke_discovery::Discoverer>>,
    outbound_tx: &mpsc::Sender<Bytes>,
    run_tx: &mpsc::Sender<RunRequest>,
    active_runs: &ActiveRuns,
) -> anyhow::Result<Option<Bytes>> {
    if line.trim_ascii().is_empty() {
        return Ok(None);
    }
    let message = match serde_json::from_slice::<Value>(line) {
        Ok(message) => message,
        Err(error) => {
            let message = format!("invalid JSON: {error}");
            return Ok(Some(
                ErrorResponse::new(None, PARSE_ERROR, message).into_json_line()?,
            ));
        }
    };
    let id = message.get("id").cloned();
    let req = match serde_json::from_value::<Request>(message) {
        Ok(req) => req,
        Err(error) => {
            let message = format!("invalid request: {error}");
            return Ok(Some(
                ErrorResponse::new(id, INVALID_REQUEST, message).into_json_line()?,
            ));
        }
    };
    let id = req.id.clone().unwrap_or(Value::Null);

    let response = match &req.method {
        RequestMethod::Initialize => Response::new(
            id,
            InitializeResponse {
                version: env!("CARGO_PKG_VERSION"),
                capabilities: Capabilities {
                    cancel: true,
                    debug: true,
                },
            },
        )
        .into_json_line()?,
        RequestMethod::Cancel => handle_cancel(req.id, req.params, active_runs)?,
        RequestMethod::Ping => Response::new(id, "pong").into_json_line()?,
        RequestMethod::Discover => {
            // `discover` takes no parameters — the server already knows
            // its own project root. Any `params` a client sends are
            // ignored rather than validated, so a malformed or absent
            // `params` can never drop the response and hang a client
            // that supplied an `id`.
            let tests =
                with_discoverer(discoverer, tryke_discovery::Discoverer::rediscover).await?;
            send_notification(
                outbound_tx,
                NotificationMethod::DiscoverComplete,
                DiscoverCompleteParams {
                    tests: tests.clone(),
                },
            )
            .await?;
            Response::new(id, serde_json::json!({ "tests": tests })).into_json_line()?
        }
        RequestMethod::DidChange => {
            return handle_did_change(req.id.clone(), req.params.clone(), discoverer, outbound_tx)
                .await;
        }
        RequestMethod::Run => return handle_run(req.id, req.params, run_tx, active_runs).await,
        RequestMethod::Unknown(method) => ErrorResponse::new(
            req.id,
            METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )
        .into_json_line()?,
    };
    Ok(Some(response))
}

fn handle_cancel(
    id: Option<Value>,
    params: Option<Value>,
    active_runs: &ActiveRuns,
) -> serde_json::Result<Bytes> {
    match serde_json::from_value::<CancelParams>(params.unwrap_or_default()) {
        Ok(CancelParams { run_id }) => Response::new(
            id.unwrap_or_default(),
            CancelResponse {
                accepted: active_runs.cancel(&run_id),
            },
        )
        .into_json_line(),
        Err(error) => ErrorResponse::new(
            id,
            INVALID_PARAMS,
            format!("invalid params for 'cancel': {error}"),
        )
        .into_json_line(),
    }
}

/// Queues a run. The dispatcher sends its response, so `None` means accepted.
async fn handle_run(
    id: Option<Value>,
    params: Option<Value>,
    run_tx: &mpsc::Sender<RunRequest>,
    active_runs: &ActiveRuns,
) -> anyhow::Result<Option<Bytes>> {
    let invalid = |id, message| -> anyhow::Result<Option<Bytes>> {
        Ok(Some(
            ErrorResponse::new(id, INVALID_PARAMS, message).into_json_line()?,
        ))
    };
    let Some(params) = params else {
        return invalid(id, "method 'run' requires params with run_id".to_string());
    };
    let params = match serde_json::from_value::<RunParams>(params) {
        Ok(params) => params,
        Err(error) => return invalid(id, format!("invalid params for 'run': {error}")),
    };
    let filter = match TestFilter::from_args(
        params.paths.as_deref().unwrap_or_default(),
        params.filter.as_deref(),
        params.markers.as_deref(),
    ) {
        Ok(filter) => filter,
        Err(error) => return invalid(id, format!("invalid params for 'run': {error}")),
    };
    let Some(active) = active_runs.register(&params.run_id, params.debug) else {
        return invalid(id, format!("run_id already in use: {}", params.run_id));
    };
    run_tx
        .send(RunRequest {
            id: id.unwrap_or_default(),
            params,
            filter,
            active,
        })
        .await
        .map_err(|_| anyhow::anyhow!("Run dispatcher is closed"))?;
    Ok(None)
}

async fn handle_did_change(
    id: Option<Value>,
    params: Option<Value>,
    discoverer: &Arc<Mutex<tryke_discovery::Discoverer>>,
    outbound_tx: &mpsc::Sender<Bytes>,
) -> anyhow::Result<Option<Bytes>> {
    let Some(params) = params else {
        return Ok(Some(
            ErrorResponse::new(
                id,
                INVALID_PARAMS,
                "method 'did_change' requires params with paths".to_string(),
            )
            .into_json_line()?,
        ));
    };
    let dc = match serde_json::from_value::<DidChangeParams>(params) {
        Ok(dc) => dc,
        Err(error) => {
            return Ok(Some(
                ErrorResponse::new(
                    id,
                    INVALID_PARAMS,
                    format!("invalid params for 'did_change': {error}"),
                )
                .into_json_line()?,
            ));
        }
    };
    if dc.paths.is_empty() {
        let tests = with_discoverer(discoverer, tryke_discovery::Discoverer::rediscover).await?;
        debug!(
            "Did_change: empty paths — full rediscover, {} tests",
            tests.len()
        );
        send_notification(
            outbound_tx,
            NotificationMethod::DiscoverComplete,
            DiscoverCompleteParams { tests },
        )
        .await?;
    } else {
        apply_change(discoverer, outbound_tx, &dc.paths).await?;
    }
    Ok(Some(
        Response::new(id.unwrap_or(Value::Null), "ok").into_json_line()?,
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        fs, io,
        pin::Pin,
        sync::Arc,
        task::{Context, Poll},
    };

    use bytes::Bytes;
    use log::LevelFilter;
    use serde::Serializer;
    use tokio::{
        sync::{Mutex, mpsc},
        time,
    };
    use tryke_discovery::Discoverer;
    use tryke_runner::WorkerPool;
    use tryke_testing::{TestProject, python_bin as test_python_bin, workspace_root};
    use tryke_types::{TestResult, TestRunHistory};

    use super::*;

    struct FailingParams;

    impl Serialize for FailingParams {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Err(serde::ser::Error::custom("intentional failure"))
        }
    }

    struct DisconnectedWriter;

    impl AsyncWrite for DisconnectedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "client disconnected",
            )))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn make_root() -> TestProject {
        TestProject::new().expect("create test project")
    }

    async fn make_owned_pool() -> WorkerPool {
        WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            std::path::Path::new("."),
            None,
            LevelFilter::Off,
            false,
        )
        .await
    }

    async fn make_pool() -> Arc<WorkerPool> {
        Arc::new(make_owned_pool().await)
    }

    fn make_run_lock() -> Arc<Mutex<()>> {
        Arc::new(Mutex::new(()))
    }

    /// Compatibility harness for request-level tests. Production requests are
    /// queued by `super::handle_request`; the harness drains that queue and
    /// executes the request so existing assertions can inspect a completed
    /// response without constructing a full connection.
    async fn handle_request(
        line: &str,
        discoverer: &Arc<Mutex<Discoverer>>,
        outbound_tx: &mpsc::Sender<Bytes>,
        worker_pool: &WorkerPool,
        run_lock: &Mutex<()>,
    ) -> anyhow::Result<Option<Bytes>> {
        let (run_tx, mut run_rx) = mpsc::channel(1);
        let response = super::handle_request(
            line.as_bytes(),
            discoverer,
            outbound_tx,
            &run_tx,
            &ActiveRuns::default(),
        )
        .await?;
        if response.is_some() {
            return Ok(response);
        }

        let request = run_rx
            .recv()
            .await
            .context("Queued request was not available to the test harness")?;
        let _run_guard = run_lock.lock().await;
        let run = execute_run(
            request.params,
            &request.filter,
            discoverer,
            outbound_tx,
            worker_pool,
            &mut SchedulingHistory::default(),
            &request.active.cancel,
        )
        .await?;
        let RunOutcome::Finished(run) = run else {
            anyhow::bail!("the debugger failed to start");
        };
        Ok(Some(Response::new(request.id, run).into_json_line()?))
    }

    fn make_discoverer(dir: &TestProject) -> Arc<Mutex<Discoverer>> {
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )))
    }

    #[tokio::test]
    async fn discovery_blocking_work_keeps_runtime_responsive() {
        let dir = make_root();
        fs::write(
            dir.root().join("test_named.py"),
            "@test\ndef test_named(): pass\n",
        )
        .expect("write test file");
        let disc = make_discoverer(&dir);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        // On this current-thread runtime, the release below can only be sent
        // if the closure's wait does not occupy the runtime thread.
        let discovery = tokio::spawn({
            let disc = Arc::clone(&disc);
            async move {
                with_discoverer(&disc, move |discoverer| {
                    let _ = entered_tx.send(());
                    let released = release_rx.recv_timeout(Duration::from_secs(10)).is_ok();
                    (released, discoverer.rediscover())
                })
                .await
            }
        });

        let entered = time::timeout(Duration::from_secs(10), entered_rx).await;
        let _ = release_tx.send(());
        let (released, tests) = discovery
            .await
            .expect("discovery task joins")
            .expect("discovery succeeds");
        assert!(matches!(entered, Ok(Ok(()))), "closure entry observed");
        assert!(released, "runtime released the blocking discovery gate");
        assert_eq!(
            tests.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["test_named"]
        );
    }

    #[tokio::test]
    async fn discovery_blocking_panic_is_reported() {
        let dir = make_root();
        let disc = make_discoverer(&dir);

        let error = with_discoverer::<()>(&disc, |_| panic!("intentional discovery panic"))
            .await
            .expect_err("panicking discovery should fail");

        assert!(
            error.chain().any(|cause| cause
                .downcast_ref::<tokio::task::JoinError>()
                .is_some_and(tokio::task::JoinError::is_panic)),
            "error should carry the panicking JoinError: {error:#}"
        );
        assert!(disc.try_lock().is_ok(), "discoverer lock was released");
    }

    #[tokio::test]
    async fn notification_reports_serialization_errors() {
        let (tx, _rx) = mpsc::channel(1);

        let error = send_notification(&tx, NotificationMethod::TestComplete, FailingParams)
            .await
            .expect_err("serialization should fail");

        assert!(matches!(
            error,
            NotificationError::Serialize {
                method: NotificationMethod::TestComplete,
                ..
            }
        ));
        assert!(error.to_string().contains("intentional failure"));
    }

    #[tokio::test]
    async fn notification_reports_closed_channels() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);

        let error = send_notification(&tx, NotificationMethod::RunComplete, ())
            .await
            .expect_err("send should fail");

        assert!(matches!(
            error,
            NotificationError::Closed {
                method: NotificationMethod::RunComplete,
            }
        ));
    }

    #[tokio::test]
    async fn notification_waits_for_capacity_instead_of_dropping_messages() {
        let (tx, mut rx) = mpsc::channel(1);
        send_notification(&tx, NotificationMethod::DiscoverComplete, ())
            .await
            .unwrap();

        let mut second = Box::pin(send_notification(&tx, NotificationMethod::RunStart, ()));
        assert!(
            time::timeout(Duration::from_millis(10), &mut second)
                .await
                .is_err(),
            "second send should wait while the queue is full",
        );

        rx.recv().await.expect("first notification");
        time::timeout(Duration::from_secs(1), second)
            .await
            .expect("second send should resume")
            .unwrap();
        let second = rx.recv().await.expect("second notification");
        let value: serde_json::Value = serde_json::from_slice(&second).unwrap();
        assert_eq!(value["method"], "run_start");
    }

    #[tokio::test]
    async fn ping_returns_pong() {
        let dir = make_root();
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "pong");
    }

    #[tokio::test]
    async fn discover_returns_tests() {
        let dir = make_root();
        fs::write(dir.root().join("test_x.py"), "@test\ndef test_x(): pass\n")
            .expect("write test file");
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"discover","params":{"root":"/ignored"}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert!(val["result"]["tests"].is_array());
    }

    #[tokio::test]
    async fn discover_without_params_returns_tests() {
        // Regression: `discover` must answer even when the client omits
        // `params`. It carries no parameters, so a missing `params` field
        // must not drop the response (which would hang a client that sent
        // an `id`).
        let dir = make_root();
        fs::write(dir.root().join("test_x.py"), "@test\ndef test_x(): pass\n")
            .expect("write test file");
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"discover"}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("discover without params must return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["id"], 1);
        assert!(val["result"]["tests"].is_array());
    }

    #[tokio::test]
    async fn run_enqueues_notifications() {
        let dir = make_root();
        let (tx, mut rx) = mpsc::channel(64);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"root":"/ignored","tests":null,"run_id":"r1"}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap();

        let mut methods = vec![];
        while let Ok(bytes) = rx.try_recv() {
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if let Some(m) = val["method"].as_str() {
                methods.push(m.to_string());
            }
        }
        assert!(methods.contains(&"run_start".to_string()));
        assert!(methods.contains(&"run_complete".to_string()));
    }

    #[tokio::test]
    async fn run_without_run_id_returns_invalid_params() {
        let dir = make_root();
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"tests":null}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn run_notifications_include_run_id() {
        let dir = make_root();
        let (tx, mut rx) = mpsc::channel(64);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"test-run-xyz","tests":null}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"]["run_id"], "test-run-xyz");

        while let Ok(bytes) = rx.try_recv() {
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let method = val["method"].as_str().unwrap_or("");
            if matches!(method, "run_start" | "run_complete" | "test_complete") {
                assert_eq!(
                    val["params"]["run_id"], "test-run-xyz",
                    "notification {method} missing run_id"
                );
            }
        }
    }

    #[tokio::test]
    async fn run_uses_cached_tests_not_rediscover() {
        let dir = make_root();
        fs::write(dir.root().join("test_x.py"), "@test\ndef test_x(): pass\n")
            .expect("write initial file");
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));

        // Populate cache via discover
        let (tx, _rx) = mpsc::channel(64);
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"discover","params":{"root":"/ignored"}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap();

        // Write a new file to disk without calling discover again
        fs::write(dir.root().join("test_y.py"), "@test\ndef test_y(): pass\n")
            .expect("write second file");

        // Run should return only cached tests (test_x), not pick up test_y
        let (tx2, mut rx2) = mpsc::channel(64);
        handle_request(
            r#"{"jsonrpc":"2.0","id":2,"method":"run","params":{"root":"/ignored","tests":null,"run_id":"r1"}}"#,
            &disc,
            &tx2,
            &pool,
            &run_lock,
        )
        .await
        .unwrap();

        let mut run_start_count = None;
        while let Ok(bytes) = rx2.try_recv() {
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if val["method"] == "run_start" {
                run_start_count = Some(val["params"]["tests"].as_array().unwrap().len());
            }
        }
        assert_eq!(
            run_start_count,
            Some(1),
            "run should use cached tests, not rediscover"
        );
    }

    #[tokio::test]
    async fn did_change_updates_discovery_and_enqueues_notification() {
        // `did_change` is the in-band signal that makes server mode
        // race-free for cooperating clients. Verify the two observable
        // side-effects:
        //   1. It returns "ok"
        //   2. It enqueues a `discover_complete` so the client refreshes
        //      its UI.
        let dir = make_root();
        let test_file = dir.root().join("test_x.py");
        fs::write(&test_file, "@test\ndef test_x(): pass\n").expect("write test file");
        let (tx, mut rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        // Populate discovery so `affected_modules` returns non-empty.
        disc.lock().await.rediscover();

        let pool = make_pool().await;
        let run_lock = make_run_lock();

        // Build the request via serde so the path is JSON-escaped
        // (Windows backslashes are escape characters in JSON strings —
        // raw `r#"..."#` interpolation produces invalid input on CI).
        let req = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "did_change",
            "params": { "paths": [test_file] },
        }))
        .unwrap();
        let resp = handle_request(&req, &disc, &tx, &pool, &run_lock)
            .await
            .unwrap()
            .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");
        let mut saw_discover_complete = false;
        while let Ok(bytes) = rx.try_recv() {
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if v["method"] == "discover_complete" {
                saw_discover_complete = true;
            }
        }
        assert!(
            saw_discover_complete,
            "did_change must enqueue a discover_complete notification",
        );
    }

    #[tokio::test]
    async fn did_change_empty_paths_triggers_full_rediscover() {
        // Panic-button form: client doesn't know which files changed.
        // Server should re-scan everything.
        let dir = make_root();
        fs::write(dir.root().join("test_y.py"), "@test\ndef test_y(): pass\n")
            .expect("write test file");
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"did_change","params":{"paths":[]}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");
    }

    #[tokio::test]
    async fn did_change_without_params_returns_invalid_params() {
        let dir = make_root();
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"did_change"}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn did_change_ignores_paths_outside_root() {
        // Defence-in-depth: `did_change` MUST refuse to refresh
        // discovery for files outside the configured project root —
        // otherwise a hostile client could pollute the import graph or
        // trigger arbitrary file parses.
        //
        // Setup: two tempdirs, one is the project root and contains a
        // test file, the other is "outside" and also contains a test
        // file. did_change sends both paths; only the in-root one
        // should reach discovery.
        let dir = make_root();
        let outside = tempfile::tempdir().expect("outside tempdir");
        let inside_file = dir.root().join("test_inside.py");
        let outside_file = outside.path().join("test_outside.py");
        fs::write(&inside_file, "@test\ndef test_inside(): pass\n").expect("write inside");
        fs::write(&outside_file, "@test\ndef test_outside(): pass\n").expect("write outside");

        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        disc.lock().await.rediscover();
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        // Both paths in the request; only inside_file should survive.
        let req = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "did_change",
            "params": { "paths": [outside_file, inside_file] },
        }))
        .unwrap();
        let resp = handle_request(&req, &disc, &tx, &pool, &run_lock)
            .await
            .unwrap()
            .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");
    }

    #[tokio::test]
    async fn did_change_excluded_paths_do_not_reach_discovery() {
        // The FS watcher applies `.gitignore` + `[tool.tryke] exclude`
        // before calling apply_change. Without parity in the
        // `did_change` path, a cooperating-but-misconfigured (or
        // malicious-local) client could ingest a `.venv/whatever.py`
        // into the import graph — and a subsequent `run` would try
        // to import + execute it.
        let dir = make_root();
        // Discoverer constructed with an explicit exclude (mirroring
        // `[tool.tryke] exclude = ["vendored/**"]`). The path we send
        // lives under that excluded prefix.
        let excluded_dir = dir.root().join("vendored");
        fs::create_dir(&excluded_dir).expect("mkdir");
        let excluded_file = excluded_dir.join("test_vendored.py");
        fs::write(&excluded_file, "@test\ndef test_v(): pass\n").expect("write");

        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let excludes = vec!["vendored/**".to_string()];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root, src_roots, &excludes, None,
        )));
        disc.lock().await.rediscover();
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let req = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "did_change",
            "params": { "paths": [excluded_file] },
        }))
        .unwrap();
        let resp = handle_request(&req, &disc, &tx, &pool, &run_lock)
            .await
            .unwrap()
            .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");
        assert!(disc.lock().await.tests().is_empty());
    }

    #[tokio::test]
    async fn did_change_non_py_paths_are_ignored() {
        // A `did_change` for non-Python files (README.md, pyproject.toml,
        // config dotfiles) must not enter discovery.
        let dir = make_root();
        let readme = dir.root().join("README.md");
        let pyproject = dir.root().join("pyproject.toml"); // already exists from make_root
        fs::write(&readme, "# project\n").expect("write readme");

        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        disc.lock().await.rediscover();
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let req = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "did_change",
            "params": { "paths": [readme, pyproject] },
        }))
        .unwrap();
        let resp = handle_request(&req, &disc, &tx, &pool, &run_lock)
            .await
            .unwrap()
            .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");
        assert!(disc.lock().await.tests().is_empty());
    }

    #[tokio::test]
    async fn did_change_all_paths_outside_root_is_noop() {
        // When every path is outside root, discovery must not change.
        let dir = make_root();
        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("test_outside.py");
        fs::write(&outside_file, "@test\ndef test_outside(): pass\n").expect("write outside");

        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let req = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "did_change",
            "params": { "paths": [outside_file] },
        }))
        .unwrap();
        let resp = handle_request(&req, &disc, &tx, &pool, &run_lock)
            .await
            .unwrap()
            .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");
        assert!(disc.lock().await.tests().is_empty());
    }

    #[tokio::test]
    async fn did_change_accepts_just_deleted_file_under_root() {
        // Regression: when a `did_change` arrives for a file the user
        // just deleted, `p.canonicalize()` fails (no inode to resolve).
        // The old fallback compared the literal input path against a
        // canonical root, which silently dropped legitimate deletions
        // when the workspace was under a symlinked prefix (macOS's
        // `/var → /private/var` is the common trigger). New behaviour:
        // canonicalise the parent and join the file name, so the
        // workspace prefix is normalised even when the leaf is gone.
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("pyproject.toml"), "").expect("write pyproject.toml");
        // Create then delete a file so canonicalize(file) will fail
        // but canonicalize(parent) succeeds. Discovery doesn't need
        // to know about it — we're testing the filter, not discovery.
        let test_file = dir.path().join("test_gone.py");
        fs::write(&test_file, "x = 1\n").expect("write");
        fs::remove_file(&test_file).expect("rm");

        let (tx, _rx) = mpsc::channel(16);
        let root = dir.path();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        disc.lock().await.rediscover();
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let req = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "did_change",
            "params": { "paths": [test_file] },
        }))
        .unwrap();
        // Pass the *non-canonical* dir.path() as root to simulate the
        // symlinked-prefix case — the handler will canonicalise it via
        // `filter_paths_in_root`'s caller (we pass canonicalised root
        // in production via the server). But here we want to verify the
        // filter survives a non-existent leaf, which is the bug the
        // P2 review feedback was about.
        let resp = handle_request(&req, &disc, &tx, &pool, &run_lock)
            .await
            .unwrap()
            .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(
            val["result"], "ok",
            "deleted-file did_change must not be rejected by the filter"
        );
    }

    #[tokio::test]
    async fn did_change_empty_paths_enqueues_discover_complete() {
        // P2: empty-paths form does a full rediscover; it MUST also
        // enqueue `discover_complete` so the client sees the
        // refresh. Without this, the empty-paths path leaves clients
        // permanently stale until the FS watcher fires (which may
        // never happen if changes are still pending).
        let dir = make_root();
        fs::write(dir.root().join("test_x.py"), "@test\ndef test_x(): pass\n")
            .expect("write test file");
        let (tx, mut rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"did_change","params":{"paths":[]}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["result"], "ok");

        let mut saw_discover_complete = false;
        while let Ok(bytes) = rx.try_recv() {
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if v["method"] == "discover_complete" {
                saw_discover_complete = true;
            }
        }
        assert!(
            saw_discover_complete,
            "empty-paths did_change must enqueue discover_complete",
        );
    }

    #[tokio::test]
    async fn unknown_method_returns_error() {
        let dir = make_root();
        let (tx, _rx) = mpsc::channel(16);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        let resp = handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"unknown_method"}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap()
        .expect("request should return a response");
        let val: serde_json::Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(val["error"]["code"], METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn session_receives_notifications_and_response() {
        // A single session must see both the run notifications and the
        // id-bearing response on the same stream.
        let dir = make_root();
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let pool = make_owned_pool().await;
        let (outbound_tx, outbound_rx) = mpsc::channel::<Bytes>(64);
        let (run_tx, run_rx) = mpsc::channel(8);
        let cancellation = CancellationToken::new();
        let dispatcher = RunDispatcher::new(
            Arc::clone(&disc),
            pool,
            outbound_tx.clone(),
            run_rx,
            cancellation.clone(),
            SchedulingHistory::default(),
        );
        let dispatcher_task = tokio::spawn(dispatcher.run());

        let (client, server_side) = tokio::io::duplex(1 << 16);
        let (server_r, server_w) = tokio::io::split(server_side);
        let handler_cancellation = cancellation.clone();
        let handler_task = tokio::spawn(async move {
            ConnectionHandler::new(
                server_r,
                server_w,
                disc,
                outbound_rx,
                outbound_tx,
                run_tx,
                handler_cancellation,
            )
            .run()
            .await
            .expect("connection handler should run");
        });

        let (client_r, mut client_w) = tokio::io::split(client);
        let run_req = r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"root":"/ignored","tests":null,"run_id":"r1"}}"#;
        client_w
            .write_all(format!("{run_req}\n").as_bytes())
            .await
            .unwrap();

        // Keep reading until the writer task has delivered both.
        let mut reader = BufReader::new(client_r);
        let mut saw_notification = false;
        let mut response: Option<serde_json::Value> = None;
        while !saw_notification || response.is_none() {
            let mut line = String::new();
            time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                .await
                .expect("session went quiet before notification + response arrived")
                .unwrap();
            let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if v.get("method").is_some() {
                saw_notification = true;
            } else if v.get("id").is_some() {
                response = Some(v);
            }
        }
        let response = response.expect("loop exits only once the response is seen");
        assert_eq!(response["result"]["run_id"], "r1");

        cancellation.cancel();
        drop(client_w);
        handler_task.await.expect("Join connection handler");
        dispatcher_task
            .await
            .expect("Join run dispatcher")
            .expect("Shut down run dispatcher");
    }

    #[tokio::test]
    async fn closing_input_finishes_accepted_runs() {
        // A client may send `run` and close stdin straight away; the run it
        // was promised must still execute and answer.
        let dir = make_root();
        let disc = make_discoverer(&dir);
        let pool = make_owned_pool().await;
        let (outbound_tx, outbound_rx) = mpsc::channel::<Bytes>(64);
        let (run_tx, run_rx) = mpsc::channel(8);
        let cancellation = CancellationToken::new();
        let dispatcher_task = tokio::spawn(
            RunDispatcher::new(
                Arc::clone(&disc),
                pool,
                outbound_tx.clone(),
                run_rx,
                cancellation.clone(),
                SchedulingHistory::default(),
            )
            .run(),
        );

        let (client, server_side) = tokio::io::duplex(1 << 16);
        let (server_r, server_w) = tokio::io::split(server_side);
        let handler_task = tokio::spawn(
            ConnectionHandler::new(
                server_r,
                server_w,
                disc,
                outbound_rx,
                outbound_tx,
                run_tx,
                cancellation,
            )
            .run(),
        );

        let (client_r, mut client_w) = tokio::io::split(client);
        client_w
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"run\",\"params\":{\"run_id\":\"r1\"}}\n",
            )
            .await
            .expect("send run request");
        client_w.shutdown().await.expect("close client input");

        let mut reader = BufReader::new(client_r);
        let mut response = None;
        while response.is_none() {
            let mut line = String::new();
            let read = time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                .await
                .expect("session went quiet before the run response")
                .expect("read from server");
            assert_ne!(read, 0, "server closed before answering the run");
            let value: serde_json::Value = serde_json::from_str(line.trim()).expect("JSON line");
            if value.get("id").is_some() {
                response = Some(value);
            }
        }
        let response = response.expect("loop exits only once the response is seen");
        assert_eq!(response["result"]["run_id"], "r1");

        time::timeout(Duration::from_secs(10), handler_task)
            .await
            .expect("handler should stop once queued runs finish")
            .expect("Join connection handler")
            .expect("connection handler should finish cleanly");
        time::timeout(Duration::from_secs(10), dispatcher_task)
            .await
            .expect("dispatcher should stop once its queue drains")
            .expect("Join run dispatcher")
            .expect("Shut down run dispatcher");
    }

    #[tokio::test]
    async fn connection_handler_reports_writer_disconnect() {
        let dir = make_root();
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let discoverer = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        let (outbound_tx, outbound_rx) = mpsc::channel(1);
        let (run_tx, _run_rx) = mpsc::channel(1);
        let (mut client, server_reader) = tokio::io::duplex(64);

        let handler = ConnectionHandler::new(
            server_reader,
            DisconnectedWriter,
            discoverer,
            outbound_rx,
            outbound_tx,
            run_tx,
            CancellationToken::new(),
        );
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();

        let error = time::timeout(Duration::from_secs(1), handler.run())
            .await
            .expect("handler should stop after writer disconnect")
            .expect_err("writer disconnect should be reported");
        assert!(
            error.to_string().contains("failed to write to client"),
            "unexpected writer error: {error:#}",
        );
    }

    #[tokio::test]
    async fn run_with_filter_restricts_tests() {
        let dir = make_root();
        fs::write(
            dir.root().join("test_x.py"),
            "@test\ndef test_alpha(): pass\n\n@test\ndef test_beta(): pass\n",
        )
        .expect("write test file");
        let (tx, mut rx) = mpsc::channel(64);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        // Populate cache
        disc.lock().await.rediscover();
        let pool = make_pool().await;
        let run_lock = make_run_lock();
        handle_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"filter":"alpha","run_id":"r1"}}"#,
            &disc,
            &tx,
            &pool,
            &run_lock,
        )
        .await
        .unwrap();

        let mut run_start_count = None;
        while let Ok(bytes) = rx.try_recv() {
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if val["method"] == "run_start" {
                run_start_count = Some(val["params"]["tests"].as_array().unwrap().len());
            }
        }
        assert_eq!(
            run_start_count,
            Some(1),
            "filter should restrict to only test_alpha"
        );
    }

    #[tokio::test]
    async fn concurrent_runs_are_serialized() {
        // Two concurrent `run` calls on the same pool should execute
        // back-to-back, not interleaved. Proof: every test_complete
        // notification between run_start(run_id=A) and run_complete(run_id=A)
        // carries run_id=A, and same for B.
        let dir = make_root();
        fs::write(
            dir.root().join("test_x.py"),
            "@test\ndef test_alpha(): pass\n\n@test\ndef test_beta(): pass\n",
        )
        .expect("write test file");
        let (tx, mut rx) = mpsc::channel(256);
        let root = dir.root();
        let src_roots = vec![root.canonicalize().unwrap_or_else(|_| root.to_path_buf())];
        let disc = Arc::new(Mutex::new(Discoverer::from_parts(
            root,
            src_roots,
            &[],
            None,
        )));
        disc.lock().await.rediscover();
        let pool = make_pool().await;
        let run_lock = make_run_lock();

        let disc_a = Arc::clone(&disc);
        let tx_a = tx.clone();
        let pool_a = Arc::clone(&pool);
        let run_lock_a = Arc::clone(&run_lock);
        let handle_a = tokio::spawn(async move {
            handle_request(
                r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"A","tests":null}}"#,
                &disc_a,
                &tx_a,
                &pool_a,
                &run_lock_a,
            )
            .await
            .unwrap();
        });
        let handle_b = tokio::spawn(async move {
            handle_request(
                r#"{"jsonrpc":"2.0","id":2,"method":"run","params":{"run_id":"B","tests":null}}"#,
                &disc,
                &tx,
                &pool,
                &run_lock,
            )
            .await
            .unwrap();
        });
        handle_a.await.unwrap();
        handle_b.await.unwrap();

        // Collect all notifications and walk them in order. Between
        // run_start(X) and run_complete(X), every event must have run_id=X.
        let mut events: Vec<(String, String)> = vec![];
        while let Ok(bytes) = rx.try_recv() {
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if let Some(m) = v["method"].as_str() {
                let rid = v["params"]["run_id"].as_str().unwrap_or("").to_string();
                events.push((m.to_string(), rid));
            }
        }

        let mut active: Option<String> = None;
        for (method, rid) in &events {
            match method.as_str() {
                "run_start" => {
                    assert!(
                        active.is_none(),
                        "run_start while another run is active: events={events:?}"
                    );
                    active = Some(rid.clone());
                }
                "run_complete" => {
                    assert_eq!(
                        active.as_ref(),
                        Some(rid),
                        "run_complete for {rid} while active is {active:?}"
                    );
                    active = None;
                }
                "test_complete" => {
                    assert_eq!(
                        active.as_ref(),
                        Some(rid),
                        "test_complete for {rid} while active is {active:?}"
                    );
                }
                _ => {}
            }
        }
        assert!(active.is_none(), "run never completed: events={events:?}");
    }

    // --- Scheduling history ---

    /// `test_failed` passes only while the `pass-failed` marker exists.
    const SCHEDULING_ORDER_SOURCE: &str = "from pathlib import Path\n\n\
        from tryke import expect, test\n\n\n\
        @test\ndef test_slow():\n    pass\n\n\n\
        @test\ndef test_failed():\n    \
        expect(Path(__file__).with_name(\"pass-failed\").exists()).to_equal(True)\n\n\n\
        @test\ndef test_unknown():\n    pass\n\n\n\
        @test\ndef test_fast():\n    pass\n";

    /// The gated test cannot finish while `gate` is absent.
    const GATED_TEST: &str = "import time\nfrom pathlib import Path\n\nfrom tryke import test\n\n\n\
        @test\ndef test_gated():\n    \
        gate = Path(__file__).with_name(\"gate\")\n    \
        deadline = time.monotonic() + 60\n    \
        while not gate.exists():\n        \
        if time.monotonic() > deadline:\n            \
        raise AssertionError(\"gate never opened\")\n        \
        time.sleep(0.01)\n";

    fn scheduling_discoverer(root: &std::path::Path) -> Discoverer {
        Discoverer::from_parts(root, vec![root.to_path_buf()], &[], None)
    }

    async fn scheduling_pool(root: &std::path::Path) -> WorkerPool {
        WorkerPool::spawn_from_parts(
            1,
            &test_python_bin(),
            root,
            Some(&[root.to_path_buf(), workspace_root().join("python")]),
            LevelFilter::Off,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn cancelled_run_reports_tests_that_already_finished() -> anyhow::Result<()> {
        let dir = make_root();
        dir.write(
            "test_order.py",
            "import pathlib\nimport time\n\nfrom tryke import test\n\n\n\
             @test\ndef finishes(): ...\n\n\n\
             @test\ndef hangs():\n    \
             pathlib.Path(__file__).with_name(\"started\").touch()\n    time.sleep(30)\n",
        )?;
        let root = dir.root();
        let mut discoverer = scheduling_discoverer(root);
        discoverer.rediscover();
        let pool = scheduling_pool(root).await;
        let units = plan_work_units(
            discoverer.tests(),
            &discoverer.hooks(),
            DistMode::File,
            ScheduleOptions::default(),
        )
        .units;
        let mut stream = pool.submit(units)?;
        // One worker runs the file in order, so the first result is waiting.
        time::timeout(Duration::from_secs(10), async {
            while !root.join("started").exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;

        let cancel = CancellationToken::new();
        cancel.cancel();
        let (outbound_tx, mut outbound_rx) = mpsc::channel(8);
        let mut summary = RunSummary::default();
        let cancelled = stream_results(
            &mut stream,
            "r",
            &outbound_tx,
            &mut SchedulingHistory::default(),
            &cancel,
            &mut summary,
        )
        .await?;

        assert!(cancelled);
        assert_eq!((summary.passed, summary.errors), (1, 0));
        assert!(outbound_rx.try_recv().is_ok(), "missing test_complete");
        pool.shutdown().await
    }

    fn find_test(tests: &[TestItem], name: &str) -> anyhow::Result<TestItem> {
        tests
            .iter()
            .find(|test| test.name == name)
            .cloned()
            .with_context(|| format!("{name} was not discovered"))
    }

    fn seed_history(
        discoverer: &Discoverer,
        records: &[(&TestItem, bool, u64)],
    ) -> anyhow::Result<()> {
        let mut history = discoverer.load_scheduling_history();
        for (test, failed, millis) in records {
            let outcome = if *failed {
                TestOutcome::Failed {
                    message: "seeded failure".into(),
                    traceback: None,
                    assertions: Vec::new(),
                    executed_lines: Vec::new(),
                }
            } else {
                TestOutcome::Passed
            };
            history.record(&TestResult {
                test: (*test).clone(),
                outcome,
                duration: Duration::from_millis(*millis),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        history.save()?;
        Ok(())
    }

    fn saved_record(root: &std::path::Path, test: &TestItem) -> Option<TestRunHistory> {
        scheduling_discoverer(root)
            .load_scheduling_history()
            .entries()
            .get(&test.id())
            .copied()
    }

    type ClientReader = BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
    type ClientWriter = tokio::io::WriteHalf<tokio::io::DuplexStream>;

    /// Sends one run request and collects its `test_complete` results until
    /// the matching id-bearing response arrives.
    async fn send_run(
        writer: &mut ClientWriter,
        reader: &mut ClientReader,
        id: u64,
        params: serde_json::Value,
    ) -> anyhow::Result<(Vec<TestResult>, serde_json::Value)> {
        let run_id = params["run_id"].clone();
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "run",
            "params": params,
        });
        writer.write_all(format!("{request}\n").as_bytes()).await?;

        let mut results = Vec::new();
        loop {
            let mut line = String::new();
            let read = time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                .await
                .context("session went quiet before the run response")??;
            anyhow::ensure!(read != 0, "server closed before answering run {id}");
            let value: serde_json::Value = serde_json::from_str(line.trim())?;
            if value["method"] == "test_complete" && value["params"]["run_id"] == run_id {
                results.push(serde_json::from_value(value["params"]["result"].clone())?);
            } else if value["id"] == id {
                return Ok((results, value["result"]["summary"].clone()));
            }
        }
    }

    fn assert_summary(summary: &serde_json::Value, passed: u64, failed: u64) {
        assert_eq!(summary["passed"], passed, "summary: {summary}");
        assert_eq!(summary["failed"], failed, "summary: {summary}");
        assert_eq!(summary["errors"], 0, "summary: {summary}");
    }

    async fn read_to_eof(reader: &mut ClientReader) -> anyhow::Result<()> {
        loop {
            let mut line = String::new();
            let read = time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                .await
                .context("server did not close its output")??;
            if read == 0 {
                return Ok(());
            }
        }
    }

    type SessionTask = tokio::task::JoinHandle<anyhow::Result<()>>;

    /// Starts a real dispatcher and connection handler over a duplex stream,
    /// holding no extra senders so closing the client input ends the session.
    fn start_session(
        discoverer: Discoverer,
        pool: WorkerPool,
        history: SchedulingHistory,
    ) -> (ClientWriter, ClientReader, SessionTask, SessionTask) {
        let disc = Arc::new(Mutex::new(discoverer));
        let (outbound_tx, outbound_rx) = mpsc::channel::<Bytes>(64);
        let (run_tx, run_rx) = mpsc::channel(8);
        let cancellation = CancellationToken::new();
        let dispatcher_task = tokio::spawn(
            RunDispatcher::new(
                Arc::clone(&disc),
                pool,
                outbound_tx.clone(),
                run_rx,
                cancellation.clone(),
                history,
            )
            .run(),
        );
        let (client, server_side) = tokio::io::duplex(1 << 16);
        let (server_r, server_w) = tokio::io::split(server_side);
        let handler_task = tokio::spawn(
            ConnectionHandler::new(
                server_r,
                server_w,
                disc,
                outbound_rx,
                outbound_tx,
                run_tx,
                cancellation,
            )
            .run(),
        );
        let (client_r, client_w) = tokio::io::split(client);
        (
            client_w,
            BufReader::new(client_r),
            handler_task,
            dispatcher_task,
        )
    }

    #[tokio::test]
    async fn scheduling_dispatcher_uses_persisted_and_live_history() -> anyhow::Result<()> {
        let fixture = TestProject::with_files([
            ("test_order.py", SCHEDULING_ORDER_SOURCE),
            ("pass-failed", ""),
        ])?;
        let root = fixture.root();
        let mut discoverer = scheduling_discoverer(root);
        let tests = discoverer.rediscover();
        let slow = find_test(&tests, "test_slow")?;
        let failed = find_test(&tests, "test_failed")?;
        let unknown = find_test(&tests, "test_unknown")?;
        let fast = find_test(&tests, "test_fast")?;
        seed_history(
            &discoverer,
            &[
                (&slow, false, 900),
                (&failed, true, 10),
                (&fast, false, 100),
            ],
        )?;
        let history = scheduling_discoverer(root).load_scheduling_history();

        let pool = scheduling_pool(root).await;
        let (mut client_w, mut reader, handler_task, dispatcher_task) =
            start_session(discoverer, pool, history);

        let (results, summary) = send_run(
            &mut client_w,
            &mut reader,
            1,
            serde_json::json!({"run_id": "r1"}),
        )
        .await?;
        let order: Vec<String> = results.iter().map(|result| result.test.id()).collect();
        assert_eq!(
            order,
            [failed.id(), unknown.id(), slow.id(), fast.id()],
            "persisted history must order the first run"
        );
        assert_summary(&summary, 4, 0);
        assert!(saved_record(root, &failed).is_some_and(|record| !record.failed));

        fixture.remove_file("pass-failed")?;
        let (results, summary) = send_run(
            &mut client_w,
            &mut reader,
            2,
            serde_json::json!({"run_id": "r2", "tests": [failed.id()]}),
        )
        .await?;
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].outcome, TestOutcome::Failed { .. }));
        assert_summary(&summary, 0, 1);

        let (results, summary) = send_run(
            &mut client_w,
            &mut reader,
            3,
            serde_json::json!({"run_id": "r3"}),
        )
        .await?;
        assert_eq!(
            results.first().map(|result| result.test.id()),
            Some(failed.id()),
            "the live failure must run first"
        );
        assert_summary(&summary, 3, 1);

        client_w.shutdown().await?;
        drop(client_w);
        read_to_eof(&mut reader).await?;
        time::timeout(Duration::from_secs(10), handler_task)
            .await
            .context("handler should stop once queued runs finish")???;
        time::timeout(Duration::from_secs(10), dispatcher_task)
            .await
            .context("dispatcher should stop once its queue drains")???;

        let record = saved_record(root, &failed).context("failed test record")?;
        assert!(record.failed);
        assert!(record.duration.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn scheduling_dispatcher_cancellation_saves_received_results() -> anyhow::Result<()> {
        let fixture = TestProject::with_files([
            (
                "test_first.py",
                "from tryke import test\n\n\n@test\ndef test_first():\n    pass\n",
            ),
            ("test_gated.py", GATED_TEST),
        ])?;
        let root = fixture.root();
        let mut discoverer = scheduling_discoverer(root);
        let tests = discoverer.rediscover();
        let first = find_test(&tests, "test_first")?;
        let gated = find_test(&tests, "test_gated")?;
        // A historical failure makes the scheduler pick `test_first` first.
        seed_history(&discoverer, &[(&first, true, 10), (&gated, false, 500)])?;
        let gated_record = saved_record(root, &gated).context("seeded gated record")?;
        let history = scheduling_discoverer(root).load_scheduling_history();

        let disc = Arc::new(Mutex::new(discoverer));
        let pool = scheduling_pool(root).await;
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Bytes>(64);
        let (run_tx, run_rx) = mpsc::channel(8);
        let cancellation = CancellationToken::new();
        let dispatcher_task = tokio::spawn(
            RunDispatcher::new(
                Arc::clone(&disc),
                pool,
                outbound_tx.clone(),
                run_rx,
                cancellation.clone(),
                history,
            )
            .run(),
        );

        let queued = super::handle_request(
            br#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"r1"}}"#,
            &disc,
            &outbound_tx,
            &run_tx,
            &ActiveRuns::default(),
        )
        .await?;
        assert!(
            queued.is_none(),
            "run requests are answered by the dispatcher"
        );

        let received = time::timeout(Duration::from_secs(30), async {
            loop {
                let bytes = outbound_rx.recv().await.context("outbound closed")?;
                let value: serde_json::Value = serde_json::from_slice(&bytes)?;
                if value["method"] == "test_complete" {
                    let result: TestResult =
                        serde_json::from_value(value["params"]["result"].clone())?;
                    return anyhow::Ok(result);
                }
            }
        })
        .await
        .context("first result never arrived")??;
        assert_eq!(received.test.id(), first.id());
        assert!(matches!(received.outcome, TestOutcome::Passed));

        cancellation.cancel();
        drop(run_tx);
        let shutdown = time::timeout(Duration::from_secs(30), dispatcher_task).await;
        fs::write(root.join("gate"), "")?;
        shutdown.context("dispatcher did not stop after cancellation")???;

        assert_eq!(
            saved_record(root, &first),
            Some(TestRunHistory {
                failed: false,
                duration: Some(received.duration),
            })
        );
        assert_eq!(saved_record(root, &gated), Some(gated_record));
        drop(outbound_rx);
        Ok(())
    }
}
