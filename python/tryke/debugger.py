"""Attach support for debug runs, built on debugpy.

Import this module only in a worker that will be debugged: debugpy is slow to
import and patches the interpreter.
"""

from __future__ import annotations

import contextlib
import logging
import os
from typing import TYPE_CHECKING

import debugpy
from debugpy.server import api

if TYPE_CHECKING:
    from collections.abc import Generator

# A child of the worker's logger, so it shares its handler and level.
_log = logging.getLogger("tryke.worker.debugger")


@contextlib.contextmanager
def _stdio_detached() -> Generator[None]:
    """Point the standard streams at the null device.

    debugpy starts an adapter process that outlives this one. If it inherited
    our pipes, the runner would not see them close when we exit.
    """
    saved = [os.dup(fd) for fd in range(3)]
    null = os.open(os.devnull, os.O_RDWR)
    try:
        for fd in range(3):
            os.dup2(null, fd)
        yield
    finally:
        for fd, saved_fd in enumerate(saved):
            os.dup2(saved_fd, fd)
            os.close(saved_fd)
        os.close(null)


class Debugger:
    """Accepts one debugger over TCP. Create at most one per process."""

    host: str
    port: int
    detached: bool

    def __init__(self) -> None:
        # A debugged child process also waits for the client to attach to it,
        # and hangs if the client does not support that.
        debugpy.configure(subProcess=False)
        with _stdio_detached():
            self.host, self.port = debugpy.listen(("127.0.0.1", 0))
        self._attached = False
        self.detached = False
        _log.debug("listening on %s:%d (pid=%d)", self.host, self.port, os.getpid())

    def ensure_attached(self) -> None:
        """Wait, without a time limit, until a debugger has attached once."""
        if not self._attached:
            _log.debug("waiting for a debugger to attach")
            debugpy.wait_for_client()
            self._attached = True
            _log.debug("debugger attached")

    def detach(self) -> None:
        """Remove every breakpoint and let paused code continue.

        Runs in a signal handler, where logging is unsafe, so the worker logs
        this later.
        """
        # debugpy has no public way to detach from inside the process.
        api.pydevd.stoptrace()
        self.detached = True
