//! End-to-end test of `tryke server` speaking newline-delimited JSON-RPC
//! 2.0 over the real binary's stdin/stdout, the way an editor plugin owns
//! a spawned server child.

use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use tryke_testing::TestProject;

fn match_body() -> &'static str {
    "from tryke import describe, expect, test\n\
     \n\
     with describe(\"match\"):\n\
     \x20   @test(\"basic\")\n\
     \x20   def basic():\n\
     \x20       expect(1).to_equal(1)\n"
}

/// One test that atomically publishes its worker PID and, while a `hold`
/// file exists at the project root, blocks so signals interrupt it mid-run.
fn pid_marker_body() -> &'static str {
    "import os\n\
     import pathlib\n\
     import time\n\
     \n\
     from tryke import test\n\
     \n\
     ROOT = pathlib.Path(__file__).resolve().parent\n\
     \n\
     \n\
     @test(\"publishes pid\")\n\
     def publishes_pid():\n\
     \x20   tmp = ROOT / \"worker.pid.tmp\"\n\
     \x20   tmp.write_text(str(os.getpid()))\n\
     \x20   os.replace(tmp, ROOT / \"worker.pid\")\n\
     \x20   hold = ROOT / \"hold\"\n\
     \x20   deadline = time.monotonic() + 30\n\
     \x20   while hold.exists() and time.monotonic() < deadline:\n\
     \x20       time.sleep(0.01)\n"
}

struct ServerSession {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    _project: TestProject,
    worker_pid: Option<u32>,
}

impl ServerSession {
    fn spawn() -> io::Result<Self> {
        Self::spawn_for(
            "server",
            TestProject::with_files([("test_match.py", match_body())])?,
        )
    }

    fn spawn_for(command: &str, project: TestProject) -> io::Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tryke"))
            .args([command, "--root"])
            .arg(project.root())
            .args(["--python", &tryke_testing::python_bin()])
            .args(["--workers", "1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child stdout was not piped"))?;
        // A reader thread decouples blocking pipe reads from the test's
        // per-line timeouts. It exits on EOF when the server shuts down.
        let (tx, rx) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            lines: rx,
            _project: project,
            worker_pid: None,
        })
    }

    /// Wait for the fixture's atomically written `worker.pid` and record it
    /// so failure cleanup can kill a worker the parent leaked.
    fn wait_for_worker_pid(&mut self) -> io::Result<u32> {
        let marker = self._project.root().join("worker.pid");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match std::fs::read_to_string(&marker) {
                Ok(contents) => {
                    let pid = contents.trim().parse::<u32>().map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid worker PID {contents:?}: {error}"),
                        )
                    })?;
                    self.worker_pid = Some(pid);
                    return Ok(pid);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "worker did not publish its PID within 30s",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    /// Wait up to 5s for the parent to exit after a signal.
    fn wait_for_exit(&mut self) -> io::Result<std::process::ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "parent did not exit within 5s of the signal",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn send(&mut self, request: impl AsRef<[u8]>) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "server stdin is closed"))?;
        stdin.write_all(&[request.as_ref(), b"\n"].concat())?;
        stdin.flush()
    }

    /// Read frames until one carries an `id` (the response — notifications
    /// have none). Every frame on stdout MUST parse as JSON: a single
    /// stray print would corrupt the protocol for real clients.
    fn read_response(&self) -> serde_json::Value {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .expect("server went quiet before sending a response");
            let value: serde_json::Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|e| panic!("non-JSON frame on stdout ({e}): {line:?}"));
            if value.get("id").is_some() {
                return value;
            }
        }
    }

    /// Close stdin (EOF) and wait for the child to exit.
    fn close_and_wait(&mut self) -> io::Result<std::process::ExitStatus> {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            assert!(
                Instant::now() < deadline,
                "server did not exit within 30s of stdin EOF"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ServerSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Never leave a blocked worker behind when an assertion fails.
        if let Some(pid) = self.worker_pid
            && process_alive(pid)
        {
            let pid = pid.to_string();
            let _ = if cfg!(windows) {
                Command::new("taskkill").args(["/F", "/PID", &pid]).status()
            } else {
                Command::new("kill").args(["-KILL", &pid]).status()
            };
        }
    }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
        .output()
        .expect("run tasklist");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn pid_marker_project(hold: bool) -> io::Result<TestProject> {
    let project = TestProject::with_files([("test_pid.py", pid_marker_body())])?;
    if hold {
        project.write("hold", "")?;
    }
    Ok(project)
}

#[cfg(unix)]
/// SIGTERM the parent, then require exit status 130 within 5s and that the
/// recorded worker no longer exists.
fn assert_sigterm_reaps_worker(session: &mut ServerSession, worker_pid: u32) -> io::Result<()> {
    assert!(
        process_alive(worker_pid),
        "worker {worker_pid} must be alive before SIGTERM"
    );
    let signal = Command::new("kill")
        .args(["-TERM", &session.child.id().to_string()])
        .status()?;
    assert!(signal.success(), "send SIGTERM to parent: {signal}");

    let status = session.wait_for_exit()?;
    assert_eq!(status.code(), Some(130), "terminated parent: {status}");
    assert!(
        !process_alive(worker_pid),
        "worker {worker_pid} outlived its parent after SIGTERM"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn server_sigterm_reaps_idle_worker() -> io::Result<()> {
    let mut session = ServerSession::spawn_for("server", pid_marker_project(false)?)?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"idle"}}"#)?;
    let run = session.read_response();
    assert_eq!(
        run["result"]["summary"]["passed"], 1,
        "expected exactly one passing test: {run}"
    );
    let worker_pid = session.wait_for_worker_pid()?;
    assert_sigterm_reaps_worker(&mut session, worker_pid)
}

#[cfg(unix)]
#[test]
fn server_sigterm_reaps_active_worker() -> io::Result<()> {
    let mut session = ServerSession::spawn_for("server", pid_marker_project(true)?)?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"active"}}"#)?;
    let worker_pid = session.wait_for_worker_pid()?;
    assert_sigterm_reaps_worker(&mut session, worker_pid)
}

#[cfg(unix)]
#[test]
fn test_sigterm_reaps_active_worker() -> io::Result<()> {
    let mut session = ServerSession::spawn_for("test", pid_marker_project(true)?)?;
    let worker_pid = session.wait_for_worker_pid()?;
    assert_sigterm_reaps_worker(&mut session, worker_pid)
}

#[test]
fn server_answers_messages_it_cannot_use_and_keeps_running() -> io::Result<()> {
    let mut session = ServerSession::spawn()?;
    let messages: [(&[u8], serde_json::Value, i64); 6] = [
        // The ID of broken JSON is unknown.
        (br#"{"jsonrpc":"2.0","id":1,"met"#, serde_json::Value::Null, -32700),
        (
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"pi\xffng\"}",
            serde_json::Value::Null,
            -32700,
        ),
        (b"42", serde_json::Value::Null, -32600),
        (br#"{"jsonrpc":"2.0","id":3,"method":7}"#, 3.into(), -32600),
        (
            br#"{"jsonrpc":"2.0","id":4,"method":"run","params":{"run_id":"r","filter":"a and ("}}"#,
            4.into(),
            -32602,
        ),
        (
            br#"{"jsonrpc":"2.0","id":5,"method":"run","params":{"run_id":"r","markers":"or"}}"#,
            5.into(),
            -32602,
        ),
    ];
    for (message, id, code) in messages {
        session.send(message)?;
        let response = session.read_response();
        assert_eq!(response["id"], id, "{response}");
        assert_eq!(response["error"]["code"], code, "{response}");
    }

    // A rejected run does not hold on to its ID, and a blank line is no message.
    session.send("")?;
    session.send(r#"{"jsonrpc":"2.0","id":6,"method":"run","params":{"run_id":"r"}}"#)?;
    let run = session.read_response();
    assert_eq!(run["id"], 6, "{run}");
    assert_eq!(run["result"]["summary"]["passed"], 1, "{run}");
    assert!(session.close_and_wait()?.success());
    Ok(())
}

#[test]
fn cancel_ends_only_the_named_run_and_keeps_the_server() -> io::Result<()> {
    let mut session = ServerSession::spawn_for("server", pid_marker_project(true)?)?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"active"}}"#)?;
    let worker_pid = session.wait_for_worker_pid()?;
    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"run","params":{"run_id":"queued"}}"#)?;
    session.send(r#"{"jsonrpc":"2.0","id":3,"method":"run","params":{"run_id":"kept"}}"#)?;

    // Neither cancelling a queued run nor an unknown one may touch the active run.
    session.send(r#"{"jsonrpc":"2.0","id":4,"method":"cancel","params":{"run_id":"queued"}}"#)?;
    session.send(r#"{"jsonrpc":"2.0","id":5,"method":"cancel","params":{"run_id":"unknown"}}"#)?;
    for (id, accepted) in [(4, true), (5, false)] {
        let response = session.read_response();
        assert_eq!(response["id"], id, "{response}");
        assert_eq!(response["result"]["accepted"], accepted, "{response}");
    }
    assert!(process_alive(worker_pid), "active run was interrupted");

    std::fs::remove_file(session._project.root().join("hold"))?;
    session.send(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#)?;
    // The active run was never cancelled, so it finishes on its own.
    let mut responses = std::collections::HashMap::new();
    for _ in 0..4 {
        let response = session.read_response();
        responses.insert(response["id"].as_i64(), response);
    }
    for (id, cancelled, passed) in [(1, false, 1), (2, true, 0), (3, false, 1)] {
        let result = &responses[&Some(id)]["result"];
        assert_eq!(result["cancelled"], cancelled, "run {id}: {result}");
        assert_eq!(result["summary"]["passed"], passed, "run {id}: {result}");
    }
    Ok(())
}

#[test]
fn cancel_kills_a_running_test_and_the_next_runs_pass() -> io::Result<()> {
    let mut session = ServerSession::spawn_for("server", pid_marker_project(true)?)?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"r"}}"#)?;
    let worker_pid = session.wait_for_worker_pid()?;
    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"run","params":{"run_id":"queued"}}"#)?;
    assert!(process_alive(worker_pid), "worker exited before the cancel");

    session.send(r#"{"jsonrpc":"2.0","id":3,"method":"cancel","params":{"run_id":"r"}}"#)?;
    let accepted = session.read_response();
    assert_eq!(accepted["result"]["accepted"], true, "{accepted}");
    let run = session.read_response();
    assert_eq!(run["id"], 1, "{run}");
    assert_eq!(run["result"]["cancelled"], true, "{run}");
    // The held test passes if it is left to finish, and the queued run would
    // then replace its worker, so a dead worker alone does not prove the kill.
    assert_eq!(run["result"]["summary"]["passed"], 0, "{run}");
    // A Windows venv's python.exe starts the real interpreter as a child,
    // which may exit just after the process the server killed.
    let deadline = Instant::now() + Duration::from_secs(5);
    while cfg!(windows) && process_alive(worker_pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !process_alive(worker_pid),
        "worker {worker_pid} outlived its cancelled run"
    );

    // The queued run survives, and the cancelled run's ID can be used again.
    std::fs::remove_file(session._project.root().join("hold"))?;
    session.send(r#"{"jsonrpc":"2.0","id":4,"method":"run","params":{"run_id":"r"}}"#)?;
    for id in [2, 4] {
        let run = session.read_response();
        assert_eq!(run["id"], id, "{run}");
        assert_eq!(run["result"]["cancelled"], false, "{run}");
        assert_eq!(run["result"]["summary"]["passed"], 1, "{run}");
    }
    Ok(())
}

/// Fixtures that log their teardown around a test that runs until stopped.
/// `test_body` runs once the worker PID is published; `teardown` runs in the
/// per-test fixture before it logs.
#[cfg(unix)]
fn cleanup_project(test_def: &str, test_body: &str, teardown: &str) -> io::Result<TestProject> {
    let source = format!(
        r#"import asyncio
import os
import pathlib
import time

from tryke import fixture, test

ROOT = pathlib.Path(__file__).resolve().parent


def log(line):
    with (ROOT / "log").open("a") as f:
        f.write(line + "\n")


@fixture(per="scope")
def scoped():
    yield
    log("scope")


@fixture
def each():
    yield
    log("teardown started")
    {teardown}
    log("test")


@test
{test_def} runs_until_stopped():
    tmp = ROOT / "worker.pid.tmp"
    tmp.write_text(str(os.getpid()))
    os.replace(tmp, ROOT / "worker.pid")
    try:
        {test_body}
    finally:
        log("unwound")
"#
    );
    TestProject::with_files([("test_cleanup.py", source.as_str())])
}

/// Cancel the project's only run and return how long the run took to answer,
/// with the fixture log. The worker must be gone by then.
#[cfg(unix)]
fn cancel_and_read_log(project: TestProject) -> io::Result<(Duration, String)> {
    let mut session = ServerSession::spawn_for("server", project)?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"r"}}"#)?;
    let worker_pid = session.wait_for_worker_pid()?;

    let cancelled_at = Instant::now();
    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"cancel","params":{"run_id":"r"}}"#)?;
    let accepted = session.read_response();
    assert_eq!(accepted["result"]["accepted"], true, "{accepted}");
    let run = session.read_response();
    let elapsed = cancelled_at.elapsed();
    assert_eq!(run["result"]["cancelled"], true, "{run}");
    assert!(!process_alive(worker_pid), "worker outlived its run");

    let log = std::fs::read_to_string(session._project.root().join("log")).unwrap_or_default();
    Ok((elapsed, log))
}

#[cfg(unix)]
#[test]
fn cancel_tears_down_fixtures_before_the_run_answers() -> io::Result<()> {
    for (test_def, body) in [
        ("def", "time.sleep(30)"),
        ("async def", "await asyncio.sleep(30)"),
        // Returns at once, so the interrupt lands during teardown.
        ("def", "pass"),
    ] {
        let project = cleanup_project(test_def, body, "time.sleep(0.5)")?;
        let (elapsed, log) = cancel_and_read_log(project)?;
        assert_eq!(
            log, "unwound\nteardown started\ntest\nscope\n",
            "{test_def}: {body}"
        );
        assert!(elapsed < Duration::from_secs(2), "{body}: {elapsed:?}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn cancel_kills_a_worker_whose_cleanup_is_stuck() -> io::Result<()> {
    let swallow = "while True:\n            try:\n                time.sleep(30)\n            \
                   except KeyboardInterrupt:\n                pass";
    for (body, teardown, expected_log) in [
        (
            "time.sleep(30)",
            "time.sleep(30)",
            "unwound\nteardown started\n",
        ),
        (swallow, "pass", ""),
    ] {
        let (elapsed, log) = cancel_and_read_log(cleanup_project("def", body, teardown)?)?;
        assert_eq!(log, expected_log);
        assert!(
            (Duration::from_secs(2)..Duration::from_secs(10)).contains(&elapsed),
            "{elapsed:?}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn server_exit_cuts_cancel_cleanup_short() -> io::Result<()> {
    let project = cleanup_project("def", "time.sleep(30)", "time.sleep(30)")?;
    let mut session = ServerSession::spawn_for("server", project)?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"r"}}"#)?;
    let worker_pid = session.wait_for_worker_pid()?;
    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"cancel","params":{"run_id":"r"}}"#)?;

    let log = session._project.root().join("log");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !log.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(log.exists(), "teardown never started");

    let stopped_at = Instant::now();
    assert_sigterm_reaps_worker(&mut session, worker_pid)?;
    let elapsed = stopped_at.elapsed();
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    Ok(())
}

#[test]
fn server_speaks_json_rpc_over_stdio() -> io::Result<()> {
    let mut session = ServerSession::spawn()?;

    // Ping → pong.
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)?;
    let pong = session.read_response();
    assert_eq!(pong["result"], "pong", "unexpected ping response: {pong}");

    // Clients gate optional requests on the advertised capabilities.
    session.send(r#"{"jsonrpc":"2.0","id":10,"method":"initialize"}"#)?;
    let initialized = session.read_response();
    assert_eq!(
        initialized["result"]["capabilities"]["cancel"], true,
        "unexpected initialize response: {initialized}"
    );

    // Run → summary with the one passing test, echoing our run_id.
    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"run","params":{"run_id":"e2e"}}"#)?;
    let run = session.read_response();
    assert_eq!(
        run["result"]["run_id"], "e2e",
        "unexpected run response: {run}"
    );
    assert_eq!(
        run["result"]["summary"]["passed"], 1,
        "expected exactly one passing test: {run}"
    );

    // EOF on stdin shuts the server down cleanly (exit code 0).
    let status = session.close_and_wait()?;
    assert!(
        status.success(),
        "server must exit cleanly on EOF: {status}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn server_exits_on_sigint_with_stdin_open() -> io::Result<()> {
    let mut session = ServerSession::spawn()?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)?;
    let pong = session.read_response();
    assert_eq!(pong["result"], "pong", "unexpected ping response: {pong}");

    let signal = Command::new("kill")
        .args(["-INT", &session.child.id().to_string()])
        .status()?;
    assert!(signal.success(), "send SIGINT to server: {signal}");

    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = session.child.try_wait()? {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "server did not exit after SIGINT while client stdin stayed open"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(130), "interrupted server: {status}");
    Ok(())
}
