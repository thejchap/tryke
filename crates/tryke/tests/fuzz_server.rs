//! Sends random valid and broken messages to a real `tryke server`.
//!
//! See "fuzz tests" in `CONTRIBUTING.md` for running this and replaying
//! failures.

use std::{
    collections::BTreeSet,
    io::{self, BufRead, BufReader, Write},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{RecvTimeoutError, channel},
    thread,
    time::Duration,
};

use proptest::{
    collection::vec,
    prelude::*,
    sample::{Index, select},
};
use serde_json::{Value, json};
use tryke_testing::{TestProject, fuzz_config};

const TESTS: &str = "from tryke import test\n\n\
    @test\ndef alpha():\n    pass\n\n\
    @test\ndef beta():\n    raise ValueError('expected')\n";

/// Filters, and the tests each one selects. `None` means the filter is
/// invalid.
const FILTERS: [(&str, Option<&[&str]>); 8] = [
    ("alpha", Some(&["alpha"])),
    ("not alpha", Some(&["beta"])),
    ("alpha or beta", Some(&["alpha", "beta"])),
    ("alpha and beta", Some(&[])),
    ("missing", Some(&[])),
    ("alpha and (", None),
    ("or", None),
    ("alpha beta", None),
];

/// JSON that is not a valid request. `ID` stands for the message's ID.
const WRONG_SHAPES: [&str; 6] = [
    r#"{"jsonrpc":"2.0","id":ID}"#,
    r#"{"jsonrpc":"2.0","id":ID,"method":7}"#,
    r#"{"jsonrpc":"2.0","id":ID,"method":null}"#,
    r#"{"jsonrpc":"2.0","id":ID,"method":"ping",}"#,
    "42",
    "null",
];

#[derive(Debug, Clone)]
enum Request {
    Ping,
    Initialize,
    Discover,
    DidChange,
    UnknownMethod,
    RunAll,
    RunFiltered(&'static str, Option<&'static [&'static str]>),
    /// Cancels the run sent as message N, whether or not there is one.
    Cancel(usize),
}

impl Request {
    fn render(&self, id: usize, project: &TestProject) -> Vec<u8> {
        let run_id = |id: usize| format!("run-{id}");
        let (method, params) = match self {
            Self::Ping => ("ping", Value::Null),
            Self::Initialize => ("initialize", Value::Null),
            Self::Discover => ("discover", Value::Null),
            Self::DidChange => (
                "did_change",
                json!({ "paths": [project.root().join("test_fuzz.py")] }),
            ),
            Self::UnknownMethod => ("unknown", Value::Null),
            Self::RunAll => ("run", json!({ "run_id": run_id(id) })),
            Self::RunFiltered(filter, _) => {
                ("run", json!({ "run_id": run_id(id), "filter": filter }))
            }
            Self::Cancel(target) => ("cancel", json!({ "run_id": run_id(*target) })),
        };
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
            .to_string()
            .into_bytes()
    }

    const fn is_valid(&self) -> bool {
        !matches!(self, Self::UnknownMethod | Self::RunFiltered(_, None))
    }

    /// The tests a run must select, or `None` when this is not a run.
    fn selected(&self) -> Option<BTreeSet<String>> {
        let names: &[&str] = match self {
            Self::RunAll => &["alpha", "beta"],
            Self::RunFiltered(_, Some(names)) => names,
            _ => return None,
        };
        Some(names.iter().map(ToString::to_string).collect())
    }
}

#[derive(Debug, Clone)]
enum Message {
    Intact(Request),
    /// The client stopped partway through a message.
    CutOff(Request, Index),
    /// A byte that is not valid UTF-8 lands inside a message.
    BadByte(Request, Index),
    WrongShape(&'static str),
}

impl Message {
    fn render(&self, id: usize, project: &TestProject) -> Vec<u8> {
        match self {
            Self::Intact(request) => request.render(id, project),
            Self::CutOff(request, at) => {
                let mut bytes = request.render(id, project);
                // At least the opening brace stays and the closing one goes.
                bytes.truncate(1 + at.index(bytes.len() - 1));
                bytes
            }
            Self::BadByte(request, at) => {
                let mut bytes = request.render(id, project);
                bytes.insert(at.index(bytes.len()), 0xff);
                bytes
            }
            Self::WrongShape(text) => text.replace("ID", &id.to_string()).into_bytes(),
        }
    }
}

fn request() -> impl Strategy<Value = Request> {
    prop_oneof![
        3 => Just(Request::Ping),
        1 => Just(Request::Initialize),
        1 => Just(Request::Discover),
        1 => Just(Request::DidChange),
        1 => Just(Request::UnknownMethod),
        1 => Just(Request::RunAll),
        3 => select(FILTERS.to_vec())
            .prop_map(|(filter, selected)| Request::RunFiltered(filter, selected)),
        1 => (0..8_usize).prop_map(Request::Cancel),
    ]
}

fn message() -> impl Strategy<Value = Message> {
    prop_oneof![
        6 => request().prop_map(Message::Intact),
        1 => (request(), any::<Index>()).prop_map(|(request, at)| Message::CutOff(request, at)),
        1 => (request(), any::<Index>()).prop_map(|(request, at)| Message::BadByte(request, at)),
        1 => select(WRONG_SHAPES.to_vec()).prop_map(Message::WrongShape),
    ]
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends every message at once, closes the server's input, and returns all it
/// sent back. A healthy server answers everything it accepted before exiting.
fn converse(project: &TestProject, input: Vec<u8>) -> io::Result<(Vec<Value>, ExitStatus)> {
    let mut server = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_tryke"))
            .args(["server", "--workers", "1", "--python"])
            .arg(tryke_testing::python_bin())
            .arg("--root")
            .arg(project.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let missing = || io::Error::other("server pipe is missing");
    let mut stdin = server.0.stdin.take().ok_or_else(missing)?;
    let stdout = server.0.stdout.take().ok_or_else(missing)?;
    // A server that stopped early closes the pipe. The missing replies report
    // that better than the write error would.
    thread::spawn(move || stdin.write_all(&input));
    let (tx, lines) = channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut frames = Vec::new();
    loop {
        match lines.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => frames.push(serde_json::from_str(&line?)?),
            Err(RecvTimeoutError::Disconnected) => return Ok((frames, server.0.wait()?)),
            Err(RecvTimeoutError::Timeout) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("server went quiet without exiting; received {frames:?}"),
                ));
            }
        }
    }
}

/// Names of the tests announced by the `run_start` of message `id`.
fn started_tests(frames: &[Value], id: usize) -> Option<BTreeSet<String>> {
    let start = frames.iter().find(|frame| {
        frame["method"] == "run_start" && frame["params"]["run_id"] == format!("run-{id}")
    })?;
    let tests = start["params"]["tests"].as_array()?;
    tests
        .iter()
        .map(|test| test["name"].as_str().map(str::to_owned))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig {
        // Every shrink attempt starts a new server.
        max_shrink_iters: 200,
        ..fuzz_config(48)
    })]

    #[test]
    fn server_answers_every_message(messages in vec(message(), 1..=8)) {
        let project = TestProject::with_files([("test_fuzz.py", TESTS)])?;
        let mut input = Vec::new();
        for (id, message) in messages.iter().enumerate() {
            input.extend(message.render(id, &project));
            input.push(b'\n');
        }
        let sent = String::from_utf8_lossy(&input).into_owned();
        let (frames, status) = converse(&project, input)?;

        let mut replies: Vec<&Value> =
            frames.iter().filter(|frame| frame.get("id").is_some()).collect();
        let mut broken = 0;
        for (id, message) in messages.iter().enumerate() {
            let Message::Intact(request) = message else {
                broken += 1;
                continue;
            };
            let (mine, rest): (Vec<&Value>, Vec<&Value>) =
                replies.into_iter().partition(|reply| reply["id"] == id);
            replies = rest;
            prop_assert_eq!(
                mine.len(), 1,
                "message {} needs one reply\nsent:\n{}exit: {}", id, sent, status
            );
            prop_assert_eq!(
                mine[0].get("error").is_none(), request.is_valid(),
                "wrong kind of reply to message {}: {}\nsent:\n{}", id, mine[0], sent
            );

            let cancelled = messages.iter().any(
                |other| matches!(other, Message::Intact(Request::Cancel(target)) if *target == id),
            );
            if cancelled {
                continue;
            }
            let selected = request.selected();
            if let Some(selected) = &selected {
                let summary = &mine[0]["result"]["summary"];
                prop_assert_eq!(&summary["passed"], usize::from(selected.contains("alpha")));
                prop_assert_eq!(&summary["failed"], usize::from(selected.contains("beta")));
            }
            prop_assert_eq!(
                started_tests(&frames, id), selected,
                "message {} started the wrong tests\nsent:\n{}", id, sent
            );
        }

        // The server may not be able to read a broken message's ID, so its
        // error may carry a null one. Only the number of errors is certain.
        prop_assert_eq!(
            replies.len(), broken,
            "each broken message needs one error reply, got {:?}\nsent:\n{}", replies, sent
        );
        prop_assert!(
            replies.iter().all(|reply| reply.get("error").is_some()),
            "a broken message was accepted: {:?}\nsent:\n{}", replies, sent
        );
        prop_assert!(status.success(), "server stopped with {}\nsent:\n{}", status, sent);
    }
}
