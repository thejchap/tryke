//! End-to-end tests of `tryke test --pdb` in a real pseudo-terminal.
#![cfg(unix)]

use std::process::{Command, Output};

use tryke_testing::TestProject;

type TestReturn = Result<(), Box<dyn std::error::Error>>;

/// Runs a command in a new pseudo-terminal, or in no terminal when there is no
/// script. The script is a list of `[text to wait for, text to type]` pairs.
///
/// Prints the terminal's output, then whether the terminal still echoes, and
/// exits with the command's status.
const TERMINAL_DRIVER: &str = r#"
import json, os, select, signal, subprocess, sys, termios, time

# Whatever goes wrong below, never outlive the test.
signal.alarm(40)

script, *command = sys.argv[1:]
steps = json.loads(script)
if not steps:
    sys.exit(subprocess.run(command, start_new_session=True).returncode)

controller, terminal = os.openpty()
pid = os.fork()
if pid == 0:
    # Stand in for the shell. macOS revokes the terminal when its session
    # leader exits, so this process must outlive the command to check it.
    os.close(controller)
    os.login_tty(terminal)
    os.environ["TERM"] = "xterm"
    # Ctrl+C reaches this process too. A handler, unlike SIG_IGN, is not
    # inherited by the command.
    signal.signal(signal.SIGINT, lambda *_: None)
    status = subprocess.call(command)
    echo = bool(termios.tcgetattr(0)[3] & termios.ECHO)
    os.write(1, f"\nterminal echo: {echo}\n".encode())
    termios.tcdrain(1)
    os._exit(status)

os.close(terminal)
seen = b""
searched = 0
deadline = time.monotonic() + 20
while (left := deadline - time.monotonic()) > 0:
    if not select.select([controller], [], [], left)[0]:
        break
    try:
        data = os.read(controller, 65536)
    except OSError:
        data = b""
    # The session is over: Linux raises an error and macOS reads nothing.
    if not data:
        break
    seen += data
    if steps and (at := seen.find(steps[0][0].encode(), searched)) >= 0:
        searched = at + len(steps[0][0])
        os.write(controller, steps.pop(0)[1].encode())
print(seen.decode(), flush=True)
if left <= 0 or time.monotonic() >= deadline:
    os.killpg(pid, signal.SIGKILL)
    sys.exit("timed out")
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
"#;

const BREAKPOINT_FIXTURE: &str = r#"from tryke import expect, test


@test
def debugged():
    price = 21
    breakpoint()
    print("stepped over", price * 2)
    expect(price).to_equal(21)


@test
def unrelated():
    expect(1).to_equal(1)
"#;

/// Run `tryke test --pdb`, typing each reply once its prompt appears.
fn debug(project: &TestProject, steps: &[(&str, &str)], args: &[&str]) -> std::io::Result<Output> {
    let script = serde_json::to_string(steps)?;
    Command::new(tryke_testing::python_bin())
        .args(["-c", TERMINAL_DRIVER, &script])
        .arg(env!("CARGO_BIN_EXE_tryke"))
        .args(["test", "--pdb", "--root"])
        .arg(project.root())
        .args(["--python", &tryke_testing::python_bin()])
        .args(args)
        .output()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn breakpoint_opens_a_prompt_and_the_run_finishes() -> TestReturn {
    // `next` and `sugar` normally redraw a status bar, which would overwrite
    // the prompt.
    for reporter in ["text", "next", "sugar"] {
        let project = TestProject::with_files([("test_debug.py", BREAKPOINT_FIXTURE)])?;
        let output = debug(
            &project,
            &[
                ("(Pdb) ", "p price * 100\n"),
                // Python versions stop on different lines at a breakpoint, so
                // name the line to step to.
                ("2100", "until 9\n"),
                ("stepped over 42", "c\n"),
            ],
            &["--reporter", reporter],
        )?;
        let text = stdout(&output);

        assert_eq!(output.status.code(), Some(0), "{reporter}: {text}");
        assert!(text.contains("2 passed"), "{reporter}: {text}");
        assert!(!text.contains("\x1b[2K"), "status bar redrawn: {text}");
    }
    Ok(())
}

#[test]
fn breakpoints_work_in_fixtures_imports_and_doctests() -> TestReturn {
    let project = TestProject::with_files([(
        "test_debug.py",
        r#"import pdb

from tryke import Depends, expect, fixture, test

where = "import"
pdb.set_trace()


@fixture
def value():
    where = "fixture"
    breakpoint()
    return 1


@test
def uses_fixture(value=Depends(value)):
    expect(value).to_equal(1)


def documented():
    """
    >>> where = "doctest"
    >>> breakpoint()
    >>> 1 + 1
    2
    """
"#,
    )])?;
    let output = debug(
        &project,
        &[
            ("(Pdb) ", "p 'in ' + where\n"),
            ("'in import'", "c\n"),
            ("(Pdb) ", "p 'in ' + where\n"),
            ("'in ", "c\n"),
            ("(Pdb) ", "p 'in ' + where\n"),
            ("'in ", "c\n"),
        ],
        &[],
    )?;
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("'in fixture'"), "{text}");
    assert!(text.contains("'in doctest'"), "{text}");
    assert!(text.contains("2 passed"), "{text}");
    Ok(())
}

#[test]
fn quitting_the_debugger_fails_only_that_test() -> TestReturn {
    let project = TestProject::with_files([("test_debug.py", BREAKPOINT_FIXTURE)])?;
    // Python 3.14 asks for confirmation. Older versions never read the "y".
    let output = debug(&project, &[("(Pdb) ", "q\ny\n")], &[])?;
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("1 failed"), "{text}");
    assert!(text.contains("1 passed"), "{text}");
    Ok(())
}

#[test]
fn fail_fast_stops_before_the_next_breakpoint() -> TestReturn {
    let project = TestProject::with_files([(
        "test_debug.py",
        r"from tryke import test


@test
def first():
    breakpoint()


@test
def second():
    breakpoint()
",
    )])?;
    // One work unit holds both tests, so the worker could start the second one
    // before the first failure is counted.
    let output = debug(&project, &[("(Pdb) ", "q\ny\n")], &["-x", "--dist", "file"])?;
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{text}");
    assert_eq!(text.matches("(Pdb) ").count(), 1, "{text}");
    assert!(text.contains("1 failed"), "{text}");
    Ok(())
}

#[test]
fn quitting_the_debugger_fails_an_xfail_test() -> TestReturn {
    let project = TestProject::with_files([(
        "test_debug.py",
        r#"from tryke import test


@test.xfail("known bug")
def expected_to_fail():
    breakpoint()
"#,
    )])?;
    let output = debug(&project, &[("(Pdb) ", "q\ny\n")], &[])?;
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("1 failed"), "{text}");
    Ok(())
}

#[test]
fn quitting_the_debugger_skips_the_rest_of_a_doctest() -> TestReturn {
    let project = TestProject::with_files([(
        "test_debug.py",
        r#"def documented():
    """
    >>> breakpoint()
    >>> breakpoint()
    """
"#,
    )])?;
    let output = debug(&project, &[("(Pdb) ", "q\ny\n")], &[])?;
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{text}");
    assert_eq!(text.matches("(Pdb) ").count(), 1, "{text}");
    assert!(text.contains("1 failed"), "{text}");
    Ok(())
}

#[test]
fn ctrl_c_at_the_prompt_restores_the_terminal() -> TestReturn {
    let project = TestProject::with_files([("test_debug.py", BREAKPOINT_FIXTURE)])?;
    let output = debug(&project, &[("(Pdb) ", "\x03")], &[])?;
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(130), "{text}");
    assert!(text.contains("terminal echo: True"), "{text}");
    Ok(())
}

#[test]
fn pdb_without_a_terminal_is_an_error() -> TestReturn {
    let project = TestProject::with_files([("test_debug.py", BREAKPOINT_FIXTURE)])?;
    let output = debug(&project, &[], &[])?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("`--pdb` needs a terminal"), "{stderr}");
    Ok(())
}
