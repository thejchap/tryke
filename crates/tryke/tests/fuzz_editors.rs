//! Damages real reporter output and checks what each editor plugin shows.
//!
//! See "fuzz tests" in `CONTRIBUTING.md` for running this and replaying
//! failures.

use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use proptest::{
    collection::vec,
    option,
    prelude::*,
    sample::{Index, select},
    test_runner::TestCaseError,
};
use serde::Deserialize;
use serde_json::Value;
use tryke_reporter::{JSONReporter, Reporter};
use tryke_testing::{fuzz_config, workspace_root};
use tryke_types::{Assertion, RunSummary, TestItem, TestOutcome, TestResult};

/// Lines that are not reporter events, such as a stray print.
const STRAY_LINES: [&str; 6] = ["42", "null", "true", "[]", "{}", "loading model..."];

/// Fields a damaged event may have set to null.
const FIELDS: [&str; 10] = [
    "/event",
    "/result",
    "/result/test",
    "/result/test/name",
    "/result/test/file_path",
    "/result/outcome",
    "/result/outcome/status",
    "/result/outcome/detail",
    "/result/outcome/detail/message",
    "/result/outcome/detail/assertions",
];

#[derive(Debug, Clone)]
enum Damage {
    None,
    /// An unrelated line before the result, which itself stays intact.
    StrayLine(&'static str),
    CutOff(Index),
    NullField(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Shown {
    Passed,
    Failed,
    Skipped,
}

/// What a plugin script in `scripts/fuzz` prints.
#[derive(Debug, Deserialize)]
struct Report {
    shown: BTreeMap<String, Shown>,
    error: Option<String>,
}

const fn expected(outcome: &TestOutcome) -> Shown {
    match outcome {
        TestOutcome::Passed | TestOutcome::XFailed { .. } => Shown::Passed,
        TestOutcome::Failed { .. } | TestOutcome::Error { .. } | TestOutcome::XPassed => {
            Shown::Failed
        }
        TestOutcome::Skipped { .. } | TestOutcome::Todo { .. } => Shown::Skipped,
    }
}

fn text() -> impl Strategy<Value = String> {
    "\\PC{0,8}"
}

fn outcome() -> impl Strategy<Value = TestOutcome> {
    let assertion = (text(), 1..100_usize, text(), text()).prop_map(
        |(expression, line, expected, received)| Assertion {
            expression,
            file: None,
            line,
            span_offset: 0,
            span_length: 0,
            expected,
            received,
            expected_arg_span: None,
        },
    );
    prop_oneof![
        2 => Just(TestOutcome::Passed),
        3 => (text(), option::of(text()), vec(assertion, 0..=2)).prop_map(
            |(message, traceback, assertions)| TestOutcome::Failed {
                message,
                traceback,
                assertions,
                executed_lines: Vec::new(),
            }
        ),
        1 => option::of(text()).prop_map(|reason| TestOutcome::Skipped { reason }),
        1 => text().prop_map(|message| TestOutcome::Error { message }),
        1 => option::of(text()).prop_map(|reason| TestOutcome::XFailed { reason }),
        1 => Just(TestOutcome::XPassed),
        1 => option::of(text()).prop_map(|description| TestOutcome::Todo { description }),
    ]
}

fn result() -> impl Strategy<Value = TestResult> {
    (
        outcome(),
        option::of(select(vec!["math", "größe"])),
        option::of(select(vec!["zero", "2 + 2"])),
        text(),
    )
        .prop_map(|(outcome, group, case_label, stdout)| TestResult {
            test: TestItem {
                module_path: "tests.test_fuzz".to_owned(),
                file_path: Some("tests/test_fuzz.py".into()),
                groups: group.into_iter().map(str::to_owned).collect(),
                case_label: case_label.map(str::to_owned),
                ..TestItem::default()
            },
            outcome,
            duration: Duration::from_millis(1),
            stdout,
            stderr: String::new(),
        })
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![
        3 => Just(Damage::None),
        1 => select(STRAY_LINES.to_vec()).prop_map(Damage::StrayLine),
        1 => any::<Index>().prop_map(Damage::CutOff),
        1 => select(FIELDS.to_vec()).prop_map(Damage::NullField),
    ]
}

/// A run's results, each with a name of its own.
fn run() -> impl Strategy<Value = Vec<(TestResult, Damage)>> {
    vec((result(), damage()), 1..=5).prop_map(|mut run| {
        for (index, (result, damage)) in run.iter_mut().enumerate() {
            result.test.name = format!("t{index}");
            // Nulling a field the result lacks leaves it intact, so it must
            // still be shown.
            if let Damage::NullField(field) = damage
                && let Some(field) = field.strip_prefix("/result")
                && serde_json::to_value(&*result)
                    .is_ok_and(|result| result.pointer(field).is_none_or(Value::is_null))
            {
                *damage = Damage::None;
            }
        }
        run
    })
}

/// The ID both plugin scripts report, relative to the project.
fn shown_id(test: &TestItem) -> String {
    let mut id = "tests/test_fuzz.py".to_owned();
    for group in &test.groups {
        id.push_str("::");
        id.push_str(group);
    }
    id.push_str("::");
    id.push_str(&test.name);
    if let Some(label) = &test.case_label {
        id.push_str(&format!("[{label}]"));
    }
    id
}

fn report(write: impl FnOnce(&mut JSONReporter<Vec<u8>>)) -> Vec<u8> {
    let mut reporter = JSONReporter::with_writer(Vec::new());
    write(&mut reporter);
    reporter.into_writer()
}

fn render(run: &[(TestResult, Damage)]) -> Result<Vec<u8>, TestCaseError> {
    let tests: Vec<TestItem> = run.iter().map(|(result, _)| result.test.clone()).collect();
    let mut output = report(|reporter| reporter.on_run_start(&tests));
    for (result, damage) in run {
        let mut line = report(|reporter| reporter.on_test_complete(result));
        match damage {
            Damage::None => {}
            Damage::StrayLine(stray) => output.extend(format!("{stray}\n").bytes()),
            Damage::CutOff(at) => {
                // Neither the closing brace nor the newline survives the cut.
                line.truncate(1 + at.index(line.len() - 2));
                line.push(b'\n');
            }
            Damage::NullField(field) => {
                let mut event: Value = serde_json::from_slice(&line)
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                if let Some(value) = event.pointer_mut(field) {
                    *value = Value::Null;
                }
                line = format!("{event}\n").into_bytes();
            }
        }
        output.extend(line);
    }
    output.extend(report(|reporter| {
        reporter.on_run_complete(&RunSummary::default());
    }));
    Ok(output)
}

/// The plugin's checkout, by default where Amp orbs put it.
fn plugin(name: &str) -> io::Result<PathBuf> {
    let directory = env::var_os("TRYKE_PLUGINS_DIR")
        .map_or_else(|| workspace_root().join("../repos"), PathBuf::from)
        .join(name);
    if directory.is_dir() {
        return Ok(directory);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "{} not found; set TRYKE_PLUGINS_DIR to the folder that holds the plugin checkouts",
            directory.display()
        ),
    ))
}

/// Runs a plugin script on `output`, delivered `chunk` bytes at a time.
fn read_with(
    program: &str,
    args: &[&str],
    script: &str,
    plugin: &Path,
    output: &[u8],
    chunk: usize,
) -> Result<Report, TestCaseError> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("output.ndjson");
    fs::write(&file, output)?;
    let finished = Command::new(program)
        .args(args)
        .arg(workspace_root().join("scripts/fuzz").join(script))
        .arg(plugin)
        .arg(&file)
        .arg(chunk.to_string())
        .output()
        .map_err(|error| TestCaseError::fail(format!("cannot run {program}: {error}")))?;
    serde_json::from_slice(&finished.stdout).map_err(|error| {
        TestCaseError::fail(format!(
            "{script} printed no report ({error}): {}",
            String::from_utf8_lossy(&finished.stderr)
        ))
    })
}

fn check(
    run: &[(TestResult, Damage)],
    output: &[u8],
    report: &Report,
) -> Result<(), TestCaseError> {
    let output = String::from_utf8_lossy(output);
    for (result, damage) in run {
        let id = shown_id(&result.test);
        let shown = report.shown.get(&id).copied();
        let expected = expected(&result.outcome);
        match damage {
            Damage::None | Damage::StrayLine(_) => prop_assert_eq!(
                shown,
                Some(expected),
                "wrong result shown for {}\nplugin error: {:?}\noutput:\n{}",
                id,
                report.error,
                output
            ),
            // A damaged result may go missing, but must not turn into a pass.
            Damage::CutOff(_) | Damage::NullField(_) => prop_assert!(
                shown != Some(Shown::Passed) || expected == Shown::Passed,
                "{} did not pass but is shown as passed\noutput:\n{}",
                id,
                output
            ),
        }
    }
    prop_assert!(
        report.error.is_none(),
        "the plugin failed: {:?}\noutput:\n{}",
        report.error,
        output
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        // Every shrink attempt starts a new process.
        max_shrink_iters: 200,
        ..fuzz_config(96)
    })]

    #[test]
    fn neovim_shows_the_right_results(run in run()) {
        let output = render(&run)?;
        let plugin = plugin("neotest-tryke")?;
        let args = ["--headless", "--clean", "-l"];
        // Neotest gives the plugin the whole file, so there are no chunks.
        let report = read_with("nvim", &args, "neovim.lua", &plugin, &output, 0)?;
        check(&run, &output, &report)?;
    }

    #[test]
    fn vscode_shows_the_right_results(run in run(), chunk in 1..200_usize) {
        let output = render(&run)?;
        let plugin = plugin("tryke-vscode")?;
        let report = read_with("node", &[], "vscode.js", &plugin, &output, chunk)?;
        check(&run, &output, &report)?;
    }
}
