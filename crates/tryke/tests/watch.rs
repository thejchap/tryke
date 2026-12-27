//! End-to-end tests of `tryke test --watch`: real file events, real workers.

use std::{
    collections::BTreeSet,
    fs,
    io::{self, BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

use proptest::{
    collection::vec,
    prelude::*,
    test_runner::{FileFailurePersistence, RngSeed},
};
use tryke_testing::{
    TestProject,
    edits::{Edit, ProjectModel, edit, initial_files},
};

const RUN_TIMEOUT: Duration = Duration::from_secs(10);

struct WatchSession {
    child: Child,
    lines: Receiver<String>,
}

impl WatchSession {
    /// Start watching `project` and return once file events are arriving.
    fn spawn(project: &TestProject) -> io::Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tryke"))
            .args(["test", "--watch", "--reporter", "json", "-j", "1"])
            .args(["--python", &tryke_testing::python_bin()])
            .arg("--root")
            .arg(project.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child stdout was not piped"))?;
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let session = Self { child, lines };

        // Watch mode does not announce that its file watcher is ready, so
        // edit an unrelated file until a run starts.
        let deadline = Instant::now() + RUN_TIMEOUT;
        for revision in 0.. {
            project.write("ready_probe.py", format!("VALUE = {revision}\n"))?;
            if session.next_run(Duration::from_millis(500))?.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "watch mode did not react to any edit",
                ));
            }
        }
        session.settle()?;
        Ok(session)
    }

    /// IDs of the tests that ran because of the edit just made.
    fn run_after_edit(&self) -> io::Result<Option<BTreeSet<String>>> {
        let finished = self.next_run(RUN_TIMEOUT)?;
        self.settle()?;
        Ok(finished)
    }

    /// Discard runs until none arrives for a while. One save can arrive as
    /// several events, and a late run must not be credited to the next edit.
    fn settle(&self) -> io::Result<()> {
        while self.next_run(Duration::from_millis(500))?.is_some() {}
        Ok(())
    }

    /// IDs of the tests that finished in the next run, or `None` when no run
    /// starts within `timeout`. A run that has started must complete.
    fn next_run(&self, timeout: Duration) -> io::Result<Option<BTreeSet<String>>> {
        let mut finished = BTreeSet::new();
        let mut started = false;
        loop {
            let timeout = if started { RUN_TIMEOUT } else { timeout };
            let line = match self.lines.recv_timeout(timeout) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) if started => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "a watch run started but did not complete",
                    ));
                }
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("watch mode exited"));
                }
            };
            let event: serde_json::Value = serde_json::from_str(&line)?;
            if event["event"] == "run_start" {
                started = true;
            } else if event["event"] == "test_complete" {
                let test = &event["result"]["test"];
                let path = test["file_path"].as_str().unwrap_or_default();
                let name = test["name"].as_str().unwrap_or_default();
                finished.insert(format!("{}::{name}", path.replace('\\', "/")));
            } else if event["event"] == "run_complete" {
                return Ok(Some(finished));
            }
        }
    }
}

impl Drop for WatchSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn creating_and_editing_a_missing_import_reruns_its_tests() -> io::Result<()> {
    let project = TestProject::with_files([
        (
            "test_a.py",
            "import helper\nfrom tryke import test\n\n@test\ndef uses_helper():\n    pass\n",
        ),
        (
            "test_b.py",
            "from tryke import test\n\n@test\ndef unrelated():\n    pass\n",
        ),
    ])?;
    let session = WatchSession::spawn(&project)?;
    let expected = Some(BTreeSet::from(["test_a.py::uses_helper".to_owned()]));

    project.write("helper.py", "VALUE = 1\n")?;
    assert_eq!(session.run_after_edit()?, expected, "after create");
    project.write("helper.py", "VALUE = 22\n")?;
    assert_eq!(session.run_after_edit()?, expected, "after edit");
    Ok(())
}

#[test]
fn saving_a_package_into_a_new_folder_reruns_its_tests() -> io::Result<()> {
    let project = TestProject::with_files([(
        "test_a.py",
        "import pkg.sub.core\nfrom tryke import test\n\n@test\ndef uses_core():\n    pass\n",
    )])?;
    let session = WatchSession::spawn(&project)?;

    project.write("pkg/sub/core.py", "VALUE = 1\n")?;
    assert_eq!(
        session.run_after_edit()?,
        Some(BTreeSet::from(["test_a.py::uses_core".to_owned()]))
    );
    Ok(())
}

#[test]
fn moving_a_folder_away_reruns_tests_that_import_from_it() -> io::Result<()> {
    let project = TestProject::with_files([
        (
            "test_a.py",
            "import pkg.core\nfrom tryke import test\n\n@test\ndef uses_core():\n    pass\n",
        ),
        ("pkg/core.py", "VALUE = 1\n"),
    ])?;
    let session = WatchSession::spawn(&project)?;

    fs::rename(project.root().join("pkg"), project.root().join("renamed"))?;
    assert_eq!(
        session.run_after_edit()?,
        Some(BTreeSet::from(["test_a.py::uses_core".to_owned()]))
    );
    Ok(())
}

#[test]
fn moving_a_folder_in_runs_the_tests_inside_it() -> io::Result<()> {
    let source = "from tryke import test\n\n@test\ndef moved():\n    pass\n";
    let project = TestProject::with_files([("test_a.py", source)])?;
    let outside = TestProject::with_files([("pkg/test_in.py", source)])?;
    let session = WatchSession::spawn(&project)?;

    fs::rename(outside.root().join("pkg"), project.root().join("pkg"))?;
    assert_eq!(
        session.run_after_edit()?,
        Some(BTreeSet::from(["pkg/test_in.py::moved".to_owned()]))
    );
    Ok(())
}

#[test]
fn one_save_causes_one_run() -> io::Result<()> {
    let project = TestProject::with_files([
        ("pkg/helper.py", "VALUE = 0\n"),
        (
            "pkg/test_in.py",
            "import pkg.helper\nfrom tryke import test\n\n@test\ndef uses_helper():\n    pass\n",
        ),
        (
            "pkg/test_other.py",
            "from tryke import test\n\n@test\ndef unrelated():\n    pass\n",
        ),
    ])?;
    let session = WatchSession::spawn(&project)?;
    let expected = [BTreeSet::from(["pkg/test_in.py::uses_helper".to_owned()])];

    // Saving also changes the folder, which Windows reports separately, and
    // running the tests writes bytecode into it.
    for save in 1..=6 {
        let contents = format!("VALUE = {save}\n");
        if save % 2 == 0 {
            project.write("pkg/helper.py", contents)?;
        } else {
            // Many editors save by renaming a temporary file.
            let temporary = project.write("pkg/helper.tmp", contents)?;
            fs::rename(&temporary, temporary.with_extension("py"))?;
        }
        let mut runs = Vec::from_iter(session.next_run(RUN_TIMEOUT)?);
        while let Some(run) = session.next_run(Duration::from_millis(500))? {
            runs.push(run);
        }
        assert_eq!(runs, expected, "after save {save}");
    }
    Ok(())
}

proptest! {
    // Environment variables such as `PROPTEST_CASES` override these values.
    #![proptest_config(ProptestConfig {
        cases: 20,
        rng_seed: RngSeed::Fixed(0),
        // Every shrink attempt starts a new watch process.
        max_shrink_iters: 40,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })]

    #[test]
    #[ignore = "slow: starts a watch process per case; see CONTRIBUTING.md"]
    fn watch_reruns_affected_tests_after_random_edits(
        initial in initial_files(),
        edits in vec(edit(), 1..=8),
    ) {
        let project = TestProject::new()?;
        let mut model = ProjectModel::default();
        model.apply(&project, &initial)?;
        let session = WatchSession::spawn(&project)?;

        for (index, edit) in edits.iter().enumerate() {
            // Deleting a file that does not exist produces no file event.
            if matches!(edit, Edit::Delete(path) if !model.contains(path)) {
                continue;
            }
            let expected = model.apply(&project, std::slice::from_ref(edit))?;
            prop_assert_eq!(
                session.run_after_edit()?,
                Some(expected),
                "wrong tests ran after edit {}: {:?}",
                index,
                edit
            );
        }
    }
}
