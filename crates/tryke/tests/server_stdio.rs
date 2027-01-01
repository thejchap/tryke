//! End-to-end test of `tryke server` speaking newline-delimited JSON-RPC
//! 2.0 over the real binary's stdin/stdout, the way an editor plugin owns
//! a spawned server child.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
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
        Self::spawn_with_log(command, project, None)
    }

    /// Like `spawn_for`, and writes debug logs to `log` if there is one.
    fn spawn_with_log(command: &str, project: TestProject, log: Option<File>) -> io::Result<Self> {
        let mut server = Command::new(env!("CARGO_BIN_EXE_tryke"));
        server
            .args([command, "--root"])
            .arg(project.root())
            .args(["--python", &tryke_testing::python_bin()])
            .args(["--workers", "1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(log) = log {
            // An inherited `RUST_LOG` would override `TRYKE_LOG`.
            server
                .env_remove("RUST_LOG")
                .env("TRYKE_LOG", "debug")
                .stderr(log);
        }
        let mut child = server.spawn()?;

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

    /// Read the next frame. Every frame on stdout MUST parse as JSON: a
    /// single stray print would corrupt the protocol for real clients.
    fn read_message(&self) -> serde_json::Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("server went quiet before sending a response");
        serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("non-JSON frame on stdout ({e}): {line:?}"))
    }

    /// Read frames until one carries an `id` (the response — notifications
    /// have none).
    fn read_response(&self) -> serde_json::Value {
        loop {
            let value = self.read_message();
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
    for capability in ["cancel", "debug"] {
        assert_eq!(
            initialized["result"]["capabilities"][capability], true,
            "unexpected initialize response: {initialized}"
        );
    }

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

/// A minimal Debug Adapter Protocol client, standing in for an editor.
struct DebugClient {
    reader: BufReader<TcpStream>,
    next_seq: u64,
}

impl DebugClient {
    fn connect(ready: &serde_json::Value) -> io::Result<Self> {
        let host = ready["params"]["host"].as_str().unwrap_or_default();
        let port = ready["params"]["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .ok_or_else(|| io::Error::other(format!("no port in {ready}")))?;
        let stream = TcpStream::connect((host, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self {
            reader: BufReader::new(stream),
            next_seq: 1,
        })
    }

    /// Attaches with breakpoints at `lines` of `file`, then lets the tests start.
    fn attach(&mut self, file: &Path, lines: &[u32]) -> io::Result<()> {
        let breakpoints: Vec<_> = lines.iter().map(|line| json!({"line": line})).collect();
        // Editors send plain Windows paths, without the verbatim prefix that
        // `canonicalize` adds.
        let file = file.to_string_lossy();
        let file = file.strip_prefix(r"\\?\").unwrap_or(&file);
        self.request("initialize", &json!({"adapterID": "tryke-test"}))?;
        self.wait_for("initialize")?;
        // debugpy rejects an attach request whose arguments are empty.
        self.request("attach", &json!({"justMyCode": true}))?;
        self.wait_for("initialized")?;
        self.request(
            "setBreakpoints",
            &json!({"source": {"path": file}, "breakpoints": breakpoints}),
        )?;
        self.wait_for("setBreakpoints")?;
        self.request("configurationDone", &json!({}))
    }

    fn request(&mut self, command: &str, arguments: &serde_json::Value) -> io::Result<()> {
        let body = json!({
            "seq": self.next_seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        })
        .to_string();
        self.next_seq += 1;
        write!(
            self.reader.get_mut(),
            "Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// Reads until the event or response called `name` and returns its body.
    fn wait_for(&mut self, name: &str) -> io::Result<serde_json::Value> {
        loop {
            let mut length = 0;
            loop {
                let mut header = String::new();
                if self.reader.read_line(&mut header)? == 0 {
                    return Err(io::Error::other(format!("debugger closed before {name}")));
                }
                match header.trim().split_once(": ") {
                    Some(("Content-Length", value)) => {
                        length = value.parse().map_err(io::Error::other)?;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            let mut body = vec![0; length];
            self.reader.read_exact(&mut body)?;
            let mut message: serde_json::Value = serde_json::from_slice(&body)?;
            assert_ne!(message["success"], false, "{message}");
            if message["event"] == name || message["command"] == name {
                return Ok(message["body"].take());
            }
        }
    }

    /// Waits until the tests pause, and returns the thread and its line.
    fn wait_for_pause(&mut self) -> io::Result<(u64, u64)> {
        let stopped = self.wait_for("stopped")?;
        let thread = stopped["threadId"]
            .as_u64()
            .ok_or_else(|| io::Error::other(format!("no thread in {stopped}")))?;
        self.request("stackTrace", &json!({"threadId": thread}))?;
        let stack = self.wait_for("stackTrace")?;
        // Shown only when the test fails, to explain an unexpected pause.
        eprintln!("Paused at {}", stack["stackFrames"][0]);
        let line = stack["stackFrames"][0]["line"]
            .as_u64()
            .ok_or_else(|| io::Error::other(format!("no line in {stack}")))?;
        Ok((thread, line))
    }
}

/// Line 5 runs at import, 10 and 15 in fixture teardown, 19 in the first test,
/// and 24 is a `breakpoint()`.
const DEBUG_SOURCE: &str = r#"import pathlib

from tryke import Depends, expect, fixture, test

VALUE = 1

@fixture
def resource() -> None:
    yield
    pathlib.Path(__file__).with_name("teardown").touch()

@fixture(per="scope")
def scoped() -> None:
    yield
    pathlib.Path(__file__).with_name("scope-teardown").touch()

@test
def first(_: None = Depends(resource), __: None = Depends(scoped)):
    expect(VALUE).to_equal(1)

@test
def second():
    marker = 2
    breakpoint()
    expect(marker).to_equal(2)
"#;

/// Starts a debug run of the tests that match `filter`, and returns its session
/// and `debug_ready` message.
fn start_debug_run(filter: &str) -> io::Result<(ServerSession, serde_json::Value)> {
    start_logged_debug_run(filter, None)
}

fn start_logged_debug_run(
    filter: &str,
    log: Option<File>,
) -> io::Result<(ServerSession, serde_json::Value)> {
    let project = TestProject::with_files([("test_debug.py", DEBUG_SOURCE)])?;
    let mut session = ServerSession::spawn_with_log("server", project, log)?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "run",
        "params": {"run_id": "dbg", "debug": true, "filter": filter},
    });
    session.send(request.to_string())?;
    let mut started = session.read_message();
    // The file watcher may still report the files created above.
    while started["method"] == "discover_complete" {
        started = session.read_message();
    }
    assert_eq!(started["method"], "run_start", "{started}");
    let ready = session.read_message();
    assert_eq!(ready["method"], "debug_ready", "{ready}");
    assert_eq!(ready["params"]["run_id"], "dbg", "{ready}");
    assert_eq!(ready["params"]["adapter"], "debugpy", "{ready}");
    session.worker_pid = ready["params"]["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok());
    assert!(session.worker_pid.is_some_and(process_alive), "{ready}");
    Ok((session, ready))
}

#[test]
fn debug_run_pauses_at_breakpoints() -> io::Result<()> {
    let (mut session, ready) = start_debug_run("first or second")?;
    let file = session._project.root().join("test_debug.py");
    let mut debugger = DebugClient::connect(&ready)?;
    debugger.attach(&file, &[5, 19])?;

    let mut lines = Vec::new();
    for _ in 0..3 {
        let (thread, line) = debugger.wait_for_pause()?;
        lines.push(line);
        debugger.request("continue", &json!({"threadId": thread}))?;
    }
    // debugpy stops on the line after a `breakpoint()` call.
    assert_eq!(lines, [5, 19, 25]);

    let run = session.read_response();
    assert_eq!(run["result"]["summary"]["passed"], 2, "{run}");
    debugger.wait_for("terminated")?;

    // The next normal run neither waits for a debugger nor reuses the process.
    session.send(
        r#"{"jsonrpc":"2.0","id":2,"method":"run","params":{"run_id":"normal","filter":"first"}}"#,
    )?;
    let run = session.read_response();
    assert_eq!(run["result"]["summary"]["passed"], 1, "{run}");
    assert!(session.close_and_wait()?.success());
    Ok(())
}

#[test]
fn debug_run_can_be_cancelled_before_and_after_attaching() -> io::Result<()> {
    // The line to pause at, or `None` to cancel while nobody has attached.
    for paused_at in [None, Some(19), Some(10), Some(15)] {
        let (mut session, ready) = start_debug_run("first")?;
        let root = session._project.root().to_path_buf();
        let mut debugger = None;
        if let Some(line) = paused_at {
            let client = debugger.insert(DebugClient::connect(&ready)?);
            client.attach(&root.join("test_debug.py"), &[line])?;
            assert_eq!(client.wait_for_pause()?.1, u64::from(line));
        }
        session.send(r#"{"jsonrpc":"2.0","id":2,"method":"cancel","params":{"run_id":"dbg"}}"#)?;
        let accepted = session.read_response();
        assert_eq!(accepted["result"]["accepted"], true, "{accepted}");
        let run = session.read_response();
        assert_eq!(run["result"]["cancelled"], true, "{run}");
        if cfg!(unix) {
            for marker in ["teardown", "scope-teardown"] {
                assert_eq!(
                    root.join(marker).exists(),
                    paused_at.is_some(),
                    "{marker}, paused at {paused_at:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn debug_run_logs_each_step_of_attaching() -> io::Result<()> {
    // Outside the tested project, whose files the server watches.
    let logs = TestProject::with_files([("server.log", "")])?;
    let path = logs.root().join("server.log");
    let (mut session, ready) = start_logged_debug_run("first", Some(File::create(&path)?))?;
    let mut debugger = DebugClient::connect(&ready)?;
    debugger.attach(&session._project.root().join("test_debug.py"), &[19])?;
    debugger.wait_for_pause()?;
    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"cancel","params":{"run_id":"dbg"}}"#)?;
    session.read_response();
    session.read_response();
    assert!(session.close_and_wait()?.success());

    let log = std::fs::read_to_string(path)?;
    let mut steps = vec![
        format!("listening on 127.0.0.1:{}", ready["params"]["port"]),
        "waiting for a debugger to attach".to_owned(),
        "debugger attached".to_owned(),
    ];
    // Windows kills the worker instead of interrupting it.
    if cfg!(unix) {
        steps.push("Debugger detached by an interrupt".to_owned());
    }
    let mut rest = log.as_str();
    for step in steps {
        let (_, after) = rest
            .split_once(&step)
            .ok_or_else(|| io::Error::other(format!("no {step:?} in order in {log}")))?;
        rest = after;
    }
    Ok(())
}

#[test]
fn debug_log_keeps_an_unfinished_last_line_of_worker_stderr() -> io::Result<()> {
    let source = "import os\n\nfrom tryke import test\n\n\n\
                  @test\ndef writes():\n    os.write(2, b'first\\nunfinished')\n";
    let logs = TestProject::with_files([("server.log", "")])?;
    let path = logs.root().join("server.log");
    let project = TestProject::with_files([("test_stderr.py", source)])?;
    let mut session = ServerSession::spawn_with_log("server", project, Some(File::create(&path)?))?;
    session.send(r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"r"}}"#)?;
    let run = session.read_response();
    assert_eq!(run["result"]["summary"]["passed"], 1, "{run}");
    assert!(session.close_and_wait()?.success());

    let log = std::fs::read_to_string(path)?;
    for line in ["Worker stderr: first", "Worker stderr: unfinished"] {
        assert!(log.contains(line), "no {line:?} in {log}");
    }
    Ok(())
}

#[test]
fn closing_input_ends_a_debug_run_nobody_attached_to() -> io::Result<()> {
    let (mut session, _ready) = start_debug_run("first or second")?;
    assert!(session.close_and_wait()?.success());
    Ok(())
}

#[cfg(unix)]
#[test]
fn debug_run_reports_tests_after_the_process_dies() -> io::Result<()> {
    let (session, ready) = start_debug_run("first or second")?;
    let file = session._project.root().join("test_debug.py");
    let mut debugger = DebugClient::connect(&ready)?;
    debugger.attach(&file, &[19])?;
    debugger.wait_for_pause()?;
    let pid = ready["params"]["pid"].to_string();
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid])
            .status()?
            .success()
    );

    // Left to a new process, `breakpoint()` would block on the RPC pipe.
    let run = session.read_response();
    assert_eq!(run["result"]["summary"]["errors"], 2, "{run}");
    Ok(())
}

#[test]
fn debug_run_without_a_debugger_to_wait_for_still_answers() -> io::Result<()> {
    let run = |project: TestProject| -> io::Result<serde_json::Value> {
        let mut session = ServerSession::spawn_for("server", project)?;
        session.send(
            r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"dbg","debug":true}}"#,
        )?;
        let answer = loop {
            let message = session.read_message();
            assert_ne!(message["method"], "debug_ready", "{message}");
            if message.get("id").is_some() {
                break message;
            }
        };
        session.send(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)?;
        assert_eq!(session.read_response()["result"], "pong");
        Ok(answer)
    };

    // With nothing to debug, a broken debugpy does not matter.
    let broken_debugpy = ("debugpy.py", "raise ImportError('debugpy is broken')\n");
    let empty = run(TestProject::with_files([broken_debugpy])?)?;
    assert_eq!(empty["result"]["summary"]["passed"], 0, "{empty}");

    let broken = run(TestProject::with_files([
        ("test_match.py", match_body()),
        broken_debugpy,
    ])?)?;
    assert_eq!(broken["error"]["code"], -32000, "{broken}");
    let message = broken["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("debugpy is broken"), "{message}");
    Ok(())
}

#[test]
fn cancelling_during_debugger_startup_lets_listen_finish() -> io::Result<()> {
    let fake_debugpy = r"from pathlib import Path
import time

ROOT = Path(__file__).resolve().parent.parent


def configure(**_kwargs):
    pass


def listen(address):
    (ROOT / 'listen_started').write_text('1')
    time.sleep(0.3)
    (ROOT / 'listen_finished').write_text('1')
    return address
";
    let project = TestProject::with_files([
        ("test_match.py", match_body()),
        ("debugpy/__init__.py", fake_debugpy),
        ("debugpy/server/__init__.py", ""),
        ("debugpy/server/api.py", ""),
    ])?;
    let started = project.root().join("listen_started");
    let finished = project.root().join("listen_finished");

    let mut session = ServerSession::spawn_for("server", project)?;
    session.send(
        r#"{"jsonrpc":"2.0","id":1,"method":"run","params":{"run_id":"dbg","debug":true}}"#,
    )?;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "debugpy.listen() never started"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    session.send(r#"{"jsonrpc":"2.0","id":2,"method":"cancel","params":{"run_id":"dbg"}}"#)?;

    let mut run = None;
    let mut cancel = None;
    while run.is_none() || cancel.is_none() {
        let message = session.read_message();
        assert_ne!(message["method"], "debug_ready", "{message}");
        match message.get("id").and_then(serde_json::Value::as_u64) {
            Some(1) => run = Some(message),
            Some(2) => cancel = Some(message),
            _ => {}
        }
    }

    let run = run.ok_or_else(|| io::Error::other("missing run response"))?;
    assert_eq!(run["result"]["cancelled"], true, "{run}");
    assert_eq!(run["result"]["summary"]["passed"], 0, "{run}");
    assert!(
        finished.exists(),
        "worker was killed mid-listen instead of letting debugpy.listen() finish"
    );
    assert!(session.close_and_wait()?.success());
    Ok(())
}
