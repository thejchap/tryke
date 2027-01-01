"""Long-lived worker process driven by the Rust runner over JSON-RPC.

The runner spawns `python -m tryke.worker`, wires the worker's stdin and
stdout up to its own pipes, and sends newline-delimited JSON-RPC 2.0
requests. The worker keeps module imports and fixture state cached across
many `run_test` calls to avoid re-paying Python startup cost on every test.

## Request shapes

Every request is one line of JSON shaped like:

    {"jsonrpc": "2.0", "id": N, "method": "<method>", "params": {...}}

Supported methods:

- `ping` → `"pong"` (used by `WorkerPool::warm` to force process spawn)
- `register_hooks {module, hooks: [HookWire...]}` → `null`
- `finalize_hooks {module}` → `null`
- `run_test    {module, function, xfail?, groups?}` → tagged outcome dict
- `run_doctest {module, object_path}` → tagged outcome dict
- `start_debugger` → `{host, port, pid}`

`start_debugger` makes this worker accept one debugger over TCP. The next
`run_test` or `run_doctest` then waits for a debugger to attach before it
imports the test module, so breakpoints in import-time code also work.

The wire format mirrors `crates/tryke_runner/src/protocol.rs`. The
result TypedDicts live in :mod:`tryke.runner` and are shared with the
playground. The hook-related request shapes are handled
at the dispatch boundary in `_register_hooks` — the Rust side
statically discovered the fixture metadata with Ruff, so the worker
just trusts the incoming list and does not re-parse source.

## Hook lifecycle

1. Runner discovers `@fixture` functions and `Depends(...)` references
   statically, builds a `HookWire` list per module, and sends
   `register_hooks` before any test in that module.
2. Worker stores the raw list in `self._hook_metadata[module]` without
   importing the module. Collection stays cheap.
3. On the first `run_test` for a module, `_get_module` imports it and
   `_get_executor` walks the stored metadata, `getattr`-ing each name
   off the imported module to resolve real callables, then builds a
   `HookExecutor` that owns fixture instances, dependency order, and
   teardown callbacks. Result is cached in `self._executors[module]`.
4. After every test in a module has run, the runner sends
   `finalize_hooks` and the executor runs `per="scope"` teardown.
5. In watch/server mode, file changes do not reach the worker over the
   wire — the runner instead kills this subprocess and respawns it.
   Each work unit installs its current hook metadata before execution,
   and only that active unit's metadata is replayed after a crash.
   `importlib.reload` is not used; a clean interpreter is the only
   reliable way to drop classes and closures captured under old definitions.

## Stopping mid-test

To cancel a run, the runner sends SIGINT and closes stdin. The interrupt
raises `KeyboardInterrupt` in the running test, and the worker tears down
every live fixture before it exits. The runner kills a worker that takes too
long. Windows has no such signal, so there the runner kills it at once.

## Interactive mode

`tryke test --pdb` passes `--pdb` to the worker. The worker then moves the
JSON-RPC channel to private file descriptors, makes stdin, stdout, and stderr
the user's terminal, and stops capturing output. `breakpoint()`,
`pdb.set_trace()`, `input()`, and other debuggers need no further support.
"""

from __future__ import annotations

import contextlib
import importlib
import io
import json
import logging
import os
import signal
import sys
import traceback
from typing import (
    TYPE_CHECKING,
    Any,
    Literal,
    NotRequired,
    TypedDict,
    assert_never,
)

import tryke_guard
from tryke.runner import (
    HookInfo,
    TestResult,
    build_executor_from_hooks,
    failed,
    run_test,
)

# Flip `tryke_guard.__TRYKE_TESTING__` on for this worker process. User
# modules imported later via `_get_module` do
# `from tryke_guard import __TRYKE_TESTING__`, which binds the (now-True)
# module attribute into their globals, causing their `if __TRYKE_TESTING__:`
# guards to execute.
#
# Process-local by construction: children spawned by user tests start with a
# fresh `tryke_guard` import that reads the env-var default (False). To opt a
# child into test mode, pass env={**os.environ, "TRYKE_TESTING": "1"}.
tryke_guard.__TRYKE_TESTING__ = True

if TYPE_CHECKING:
    from types import FrameType, ModuleType
    from typing import TextIO

    from tryke.debugger import Debugger
    from tryke.hooks import HookExecutor

_log = logging.getLogger("tryke.worker")

_PDB_FLAG = "--pdb"


class DebuggerAddress(TypedDict):
    """Where a debugger can attach to this worker."""

    host: str
    port: int
    pid: int


type _DispatchResult = TestResult | DebuggerAddress | str | None


class _InvalidParamsError(Exception):
    """Missing or invalid JSON-RPC method parameter."""


_Method = Literal[
    "ping",
    "register_hooks",
    "finalize_hooks",
    "run_test",
    "run_doctest",
    "start_debugger",
]
"""Tryke RPC methods"""

_JSONRPCErrorCode = Literal[-32700, -32600, -32601, -32602, -32603]
"""
code	message	meaning
-32700	Parse error	Invalid JSON was received by the server.
An error occurred on the server while parsing the JSON text.
-32600	Invalid Request	The JSON sent is not a valid Request object.
-32601	Method not found	The method does not exist / is not available.
-32602	Invalid params	Invalid method parameter(s).
-32603	Internal error	Internal JSON-RPC error.
-32000 to -32099	Server error	Reserved for implementation-defined server-errors.
The remainder of the space is available for application defined errors.
"""


class _JSONRPCError(TypedDict):
    code: _JSONRPCErrorCode
    message: str
    data: NotRequired[Any]
    traceback: NotRequired[str]


class _JSONRPCResponse(TypedDict):
    """https://www.jsonrpc.org/specification#response_object"""

    id: NotRequired[int | str | None]
    jsonrpc: Literal["2.0"]
    result: NotRequired[Any]
    error: NotRequired[_JSONRPCError]


class Worker:
    def __init__(
        self,
        input_stream: TextIO,
        output_stream: TextIO,
        *,
        interactive: bool = False,
    ) -> None:
        self._input = input_stream
        self._output = output_stream
        # The standard streams are the user's terminal, so leave them alone.
        self._interactive = interactive
        self._modules: dict[str, ModuleType] = {}
        # Hook metadata registered per module by the runner (from JSON-RPC).
        self._hook_metadata: dict[str, list[HookInfo]] = {}
        # Hook executors cached per module.
        self._executors: dict[str, HookExecutor] = {}
        self._running_test = False
        self._debugger: Debugger | None = None
        # Set by an interrupt that arrived while no test could receive it.
        self._interrupted = False

    def run(self) -> None:
        try:
            self._serve()
        except KeyboardInterrupt:
            self._finalize_all()
            raise
        self._finalize_all()

    def on_interrupt(self, _signum: int, _frame: FrameType | None) -> None:
        """Interrupt the running test, but let fixture teardown finish."""
        # Code paused at a breakpoint would stay paused, or pause again on its next
        # line, so fixture teardown can only finish without the debugger.
        if self._debugger is not None:
            self._debugger.detach()
        if self._running_test and not any(
            executor.tearing_down for executor in self._executors.values()
        ):
            raise KeyboardInterrupt
        self._interrupted = True

    def _finalize_all(self) -> None:
        """Tear down fixtures left over from a unit that did not finish."""
        if self._debugger is not None and self._debugger.detached:
            _log.debug("Debugger detached by an interrupt; finishing fixture teardown")
        for module_name, executor in self._executors.items():
            try:
                executor.finalize()
            except Exception:  # noqa: BLE001
                _log.exception("fixture teardown failed: module=%s", module_name)

    def _serve(self) -> None:
        for raw in self._input:
            if self._interrupted:
                return
            line = raw.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
            except json.JSONDecodeError as exc:
                self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": None,
                        "error": {
                            "code": -32700,
                            "message": str(exc),
                        },
                    }
                )
                continue

            id_ = req.get("id")
            method = req.get("method", "")
            params = req.get("params") or {}

            try:
                self._running_test = method in {"run_test", "run_doctest"}
                # An interrupt since the check above was only recorded.
                if self._interrupted:
                    return
                try:
                    result = self._call(method, params)
                finally:
                    self._running_test = False
                self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": id_,
                        "result": result,
                    }
                )
            except _InvalidParamsError as exc:
                self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": id_,
                        "error": {
                            "code": -32602,
                            "message": str(exc),
                        },
                    }
                )
            except Exception as exc:  # noqa: BLE001
                self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": id_,
                        "error": {
                            "code": -32603,
                            "message": str(exc),
                            # TODO(thejchap) change to data # noqa: FIX002, TD003, TD004
                            "traceback": traceback.format_exc(),
                        },
                    }
                )

    def _call(self, method: _Method, params: dict[str, object]) -> _DispatchResult:
        """Dispatch a request, with the handling that debugged tests need."""
        if self._running_test and self._debugger is not None:
            self._debugger.ensure_attached()
        try:
            return self._dispatch(method, params)
        except SystemExit as exc:
            # Since Python 3.14, quitting pdb exits the interpreter. Fail the
            # test instead, as older versions do.
            if not (self._interactive and self._running_test):
                raise
            return failed(
                0,
                f"{type(exc).__name__}: {exc}",
                traceback.format_exc(),
                [],
                "",
                "",
            )

    def _write(self, obj: _JSONRPCResponse) -> None:
        self._output.write(json.dumps(obj) + "\n")
        self._output.flush()

    def _require_str(
        self,
        params: dict[str, object],
        key: str,
        method: str,
    ) -> str:
        if key not in params:
            msg = f"method '{method}' requires parameter '{key}'"
            raise _InvalidParamsError(msg)
        value = params[key]
        if not isinstance(value, str):
            msg = (
                f"method '{method}' parameter '{key}'"
                f" must be a string, got {type(value).__name__}"
            )
            raise _InvalidParamsError(msg)
        return value

    def _dispatch(
        self,
        method: _Method,
        params: dict[str, object],
    ) -> _DispatchResult:
        match method:
            case "ping":
                return "pong"
            case "register_hooks":
                return self._register_hooks(
                    self._require_str(params, "module", method),
                    params.get("hooks", []),
                )
            case "finalize_hooks":
                return self._finalize_hooks(
                    self._require_str(params, "module", method),
                )
            case "start_debugger":
                return self._start_debugger()
            case "run_test":
                xfail_raw = params.get("xfail")
                raw_groups = params.get("groups", [])
                groups = (
                    [str(g) for g in raw_groups] if isinstance(raw_groups, list) else []
                )
                case_label_raw = params.get("case_label")
                case_label = str(case_label_raw) if case_label_raw is not None else None
                return self._run_test(
                    self._require_str(params, "module", method),
                    self._require_str(params, "function", method),
                    xfail=(str(xfail_raw) if xfail_raw is not None else None),
                    groups=groups,
                    case_label=case_label,
                )
            case "run_doctest":
                return self._run_doctest(
                    self._require_str(params, "module", method),
                    str(params.get("object_path", "")),
                )
        assert_never(method)

    def _start_debugger(self) -> DebuggerAddress:
        # Slow to import, so only debug runs may pay for it.
        from tryke.debugger import Debugger  # noqa: PLC0415

        debugger = Debugger()
        self._debugger = debugger
        return {"host": debugger.host, "port": debugger.port, "pid": os.getpid()}

    def _get_module(self, module_name: str) -> ModuleType:
        if self._interactive and module_name not in self._modules:
            self._modules[module_name] = importlib.import_module(module_name)
        if module_name not in self._modules:
            # Redirect both sys.stdout (Python-level) and fd 1 (C-level)
            # during import so that libraries which write to the real stdout
            # via cffi/ctypes (e.g. weasyprint) don't corrupt the json-rpc
            # channel.  Captured output is re-emitted on stderr instead.
            buf = io.StringIO()
            saved_fd = os.dup(1)
            os.dup2(2, 1)  # point fd 1 at stderr
            try:
                with contextlib.redirect_stdout(buf):
                    mod = importlib.import_module(module_name)
            finally:
                os.dup2(saved_fd, 1)
                os.close(saved_fd)
                captured = buf.getvalue()
                if captured:
                    sys.stderr.write(captured)
            self._modules[module_name] = mod
            return mod
        return self._modules[module_name]

    def _register_hooks(
        self,
        module_name: str,
        hooks: object,
    ) -> None:
        """Store statically-discovered hook metadata for a module.

        The runner calls this once per module before any `run_test` for
        that module, passing a list of ``HookWire`` dicts (see
        ``crates/tryke_runner/src/protocol.rs``). We deliberately do not
        import ``module_name`` here: importing is deferred to
        :meth:`_get_module` so that collection stays cheap and failed
        imports surface as test failures instead of crashing the worker.

        Any previously-cached :class:`HookExecutor` for this module is
        dropped so the next test rebuilds fixtures from the fresh
        metadata — this matters when consecutive work units carry different
        metadata for the same module.
        """
        if not isinstance(hooks, list):
            return
        typed: list[HookInfo] = []
        for entry in hooks:
            if not isinstance(entry, dict):
                continue
            h: dict[str, object] = {str(k): v for k, v in entry.items()}
            name_val = h.get("name")
            if not isinstance(name_val, str):
                continue
            raw_groups = h.get("groups", [])
            groups = (
                [str(g) for g in raw_groups] if isinstance(raw_groups, list) else []
            )
            raw_ln = h.get("line_number", 0)
            line_number = raw_ln if isinstance(raw_ln, int) else 0
            typed.append(
                {"name": name_val, "groups": groups, "line_number": line_number}
            )
        self._hook_metadata[module_name] = typed
        # Invalidate any cached executor for this module.
        self._executors.pop(module_name, None)
        _log.debug("register_hooks: module=%s hook_count=%d", module_name, len(hooks))

    def _finalize_hooks(self, module_name: str) -> None:
        """Run scope-level teardown for a module's `per="scope"` fixtures."""
        executor = self._executors.get(module_name)
        if executor is not None:
            executor.finalize()

    def _get_executor(self, module_name: str) -> HookExecutor:
        """Build (or return cached) HookExecutor for a module."""
        if module_name in self._executors:
            return self._executors[module_name]

        hook_meta = self._hook_metadata.get(module_name, [])
        mod = self._get_module(module_name)
        # Keep the executor entry even when no fixtures were registered so
        # Depends() resolution always runs through the shared resolver.
        executor = build_executor_from_hooks(mod, hook_meta)
        self._executors[module_name] = executor
        return executor

    def _run_test(
        self,
        module_name: str,
        function_name: str,
        *,
        xfail: str | None = None,
        groups: list[str] | None = None,
        case_label: str | None = None,
    ) -> TestResult:
        try:
            mod = self._get_module(module_name)
            fn = getattr(mod, function_name)
        except Exception as exc:  # noqa: BLE001
            return failed(
                0,
                f"{type(exc).__name__}: {exc}",
                traceback.format_exc(),
                [],
                "",
                "",
            )

        return run_test(
            fn,
            executor=self._get_executor(module_name),
            xfail=xfail,
            groups=groups,
            case_label=case_label,
            capture=not self._interactive,
        )

    def _run_doctest(
        self,
        module_name: str,
        object_path: str,
    ) -> TestResult:
        try:
            mod = self._get_module(module_name)
        except Exception as exc:  # noqa: BLE001
            return failed(
                0,
                f"{type(exc).__name__}: {exc}",
                traceback.format_exc(),
                [],
                "",
                "",
            )
        # Imports readline on some Python versions, which must not happen before
        # `_claim_terminal`.
        from tryke.doctest_runner import run_doctest  # noqa: PLC0415

        return run_doctest(mod, object_path, capture=not self._interactive)


def _claim_terminal() -> tuple[TextIO, TextIO]:
    """Make the terminal this process's stdio and return the RPC streams.

    Replacing the file descriptors, and not only ``sys.stdin`` and
    ``sys.stdout``, is what lets ``input()`` use readline, so the pdb prompt
    gets line editing and history.
    """
    rpc_input = open(os.dup(0), encoding="utf-8")  # noqa: PTH123, SIM115
    rpc_output = open(os.dup(1), "w", encoding="utf-8")  # noqa: PTH123, SIM115
    if sys.platform == "win32":
        input_name, output_name = "CONIN$", "CONOUT$"
    else:
        input_name = output_name = "/dev/tty"
    for name, targets in ((input_name, (0,)), (output_name, (1, 2))):
        terminal = os.open(name, os.O_RDWR)
        for target in targets:
            os.dup2(terminal, target)
        os.close(terminal)
    # The original streams were set up for pipes, so they buffer whole blocks.
    sys.stdin = open(0, closefd=False)  # noqa: SIM115
    sys.stdout = open(1, "w", buffering=1, closefd=False)  # noqa: SIM115
    sys.stderr = open(  # noqa: SIM115
        2, "w", buffering=1, errors="backslashreplace", closefd=False
    )
    return rpc_input, rpc_output


def _configure_logging_from_env() -> None:
    """Configure worker logging from the resolved ``TRYKE_LOG`` level.

    The Rust runner always sets ``TRYKE_LOG=<level>`` on the worker
    environment. A directly invoked worker remains off when the variable
    is absent, and ``OFF`` explicitly disables logging.

    Accepts ``OFF`` / ``ERROR`` / ``WARN`` / ``INFO`` / ``DEBUG`` /
    ``TRACE``.
    Output goes to stderr so it never contaminates the JSON-RPC stream
    on stdout.
    """
    level_name = os.environ.get("TRYKE_LOG", "").strip().upper()
    if not level_name or level_name == "OFF":
        return
    # Map TRACE to DEBUG since stdlib logging has no TRACE level.
    if level_name == "TRACE":
        level_name = "DEBUG"
    level = logging.getLevelNamesMapping().get(level_name)
    if level is None:
        return
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(
        logging.Formatter("tryke.worker[%(process)d] %(levelname)s %(message)s")
    )
    _log.addHandler(handler)
    _log.setLevel(level)
    _log.propagate = False


def main() -> None:
    interactive = _PDB_FLAG in sys.argv
    if interactive:
        # Code under test may parse `sys.argv`.
        sys.argv.remove(_PDB_FLAG)
        rpc_input, rpc_output = _claim_terminal()
    else:
        rpc_input, rpc_output = sys.stdin, sys.stdout
    _configure_logging_from_env()
    _log.debug("Worker main: starting (pid=%d)", os.getpid())
    worker = Worker(rpc_input, rpc_output, interactive=interactive)
    if sys.platform != "win32":
        signal.signal(signal.SIGINT, worker.on_interrupt)
    worker.run()


if __name__ == "__main__":
    main()
