"""Doctest execution, kept apart from :mod:`tryke.runner` on purpose.

Importing ``doctest`` imports ``pdb``, which imports ``readline`` up to Python
3.13.7. On macOS, readline never shows a prompt if it was imported while stdin
was still the worker's RPC pipe. The worker must therefore import this module
only after it has claimed the terminal.
"""

from __future__ import annotations

import bdb
import contextlib
import doctest
import io
import sys
import time
import traceback
from typing import TYPE_CHECKING

from tryke.runner import TestResult, failed, passed

if TYPE_CHECKING:
    from collections.abc import Callable
    from types import TracebackType


class _DebuggerQuitError(Exception):
    """The user quit the debugger while a doctest was running."""


class _DebuggableDocTestRunner(doctest.DocTestRunner):
    """Stops at a debugger quit, which doctest treats as one failed example.

    Without this, the remaining examples would run and could open the debugger
    again.
    """

    def report_unexpected_exception(
        self,
        out: Callable[[str], object],
        test: doctest.DocTest,
        example: doctest.Example,
        exc_info: tuple[type[BaseException], BaseException, TracebackType],
    ) -> None:
        super().report_unexpected_exception(out, test, example, exc_info)
        # Since Python 3.14, quitting pdb raises `SystemExit`.
        if issubclass(exc_info[0], (bdb.BdbQuit, SystemExit)):
            raise _DebuggerQuitError


def run_doctest(
    mod: object,
    object_path: str,
    *,
    capture: bool = True,
) -> TestResult:
    """Execute the doctest(s) for *object_path* on *mod*.

    Walks ``object_path`` off *mod* (e.g. ``"Foo.bar"``), finds all
    contained DocTests, and runs them with stdout/stderr captured
    unless *capture* is false.
    Returns a failed result if any examples failed, otherwise passed.
    """
    try:
        obj = mod
        if object_path:
            for attr in object_path.split("."):
                obj = getattr(obj, attr)
    except Exception as exc:  # noqa: BLE001
        return failed(
            0,
            f"{type(exc).__name__}: {exc}",
            traceback.format_exc(),
            [],
            "",
            "",
        )

    finder_name = object_path or getattr(mod, "__name__", "")
    finder = doctest.DocTestFinder(verbose=False, recurse=False)
    tests = finder.find(obj, name=finder_name)
    output_buf = io.StringIO()
    stdout_buf = io.StringIO()
    stderr_buf = io.StringIO()
    runner_type = doctest.DocTestRunner if capture else _DebuggableDocTestRunner
    runner = runner_type(verbose=False, optionflags=doctest.ELLIPSIS)
    debugger_quit = False

    start = time.monotonic()
    with (
        contextlib.redirect_stdout(stdout_buf if capture else sys.stdout),
        contextlib.redirect_stderr(stderr_buf if capture else sys.stderr),
    ):
        try:
            for dt in tests:
                runner.run(dt, out=output_buf.write, clear_globs=False)
        except _DebuggerQuitError:
            debugger_quit = True

    ms = int((time.monotonic() - start) * 1000)
    with contextlib.redirect_stdout(io.StringIO()):
        summary = runner.summarize(verbose=False)
    out = stdout_buf.getvalue()
    err = stderr_buf.getvalue()

    # An aborted run is missing from the summary.
    if debugger_quit or summary.failed > 0:
        return failed(ms, output_buf.getvalue(), None, [], out, err)
    return passed(ms, out, err)
