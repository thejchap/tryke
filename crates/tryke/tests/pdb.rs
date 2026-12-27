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
import json, os, pty, select, subprocess, sys, termios, time

script, *command = sys.argv[1:]
steps = json.loads(script)
if not steps:
    sys.exit(subprocess.run(command, start_new_session=True).returncode)

# The parent keeps its own copy of the terminal, so it can read the settings
# after the command exits.
controller, terminal = os.openpty()
pid = os.fork()
if pid == 0:
    os.login_tty(terminal)
    os.environ["TERM"] = "xterm"
    os.execv(command[0], command)

seen = b""
searched = 0
status = None
deadline = time.monotonic() + 20
while time.monotonic() < deadline:
    # Check for the exit first, so that the last output is still read.
    done, wait_status = os.waitpid(pid, os.WNOHANG)
    while select.select([controller], [], [], 0.05)[0]:
        seen += os.read(controller, 65536)
    if done:
        status = os.waitstatus_to_exitcode(wait_status)
        break
    if steps and (at := seen.find(steps[0][0].encode(), searched)) >= 0:
        searched = at + len(steps[0][0])
        os.write(controller, steps.pop(0)[1].encode())
sys.stdout.write(seen.decode())
if status is None:
    os.kill(pid, 9)
    sys.exit("timed out")
echo = bool(termios.tcgetattr(terminal)[3] & termios.ECHO)
print(f"\nterminal echo: {echo}")
sys.exit(status)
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
