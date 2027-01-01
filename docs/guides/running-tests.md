# Running tests

## Basic usage

Start the default watch loop (press `q` or Ctrl-C to exit):

```bash
tryke
```

Run all tests in your project:

```bash
tryke test
```

Or run once without installing:

```bash
uvx tryke test
```

## Specifying paths

Pass one or more file or directory paths to restrict which tests are collected:

```bash
tryke test tests/test_math.py
tryke test tests/unit/ tests/integration/
```

### `file:line` syntax

Jump to a specific test by pointing at the line where it's defined:

```bash
tryke test tests/test_math.py:12
```

Tryke runs the test whose definition spans that line. This is especially useful from editor integrations that can resolve the cursor position.

## Collecting without running

Use `--collect-only` to list discovered tests without executing them:

```bash
tryke test --collect-only
```

This is useful for verifying [filtering](filtering.md) expressions or checking that Tryke sees your tests.

## Stopping on failure

Stop after the first failure with `-x` / `--fail-fast`:

```bash
tryke test -x
```

Stop after N failures with `--maxfail`:

```bash
tryke test --maxfail 3
```

## Debugging with pdb

Put `breakpoint()` in a test, a fixture, or the code under test, and run with `--pdb`:

```bash
tryke test tests/test_math.py --pdb
```

```text
> /path/to/project/tests/test_math.py(7)total()
-> breakpoint()
(Pdb) p price
3
(Pdb) c
```

The usual [pdb commands](https://docs.python.org/3/library/pdb.html#debugger-commands) work, and `c` continues the run. `pdb.set_trace()` and debuggers selected with `PYTHONBREAKPOINT` work too. In doctests, use pdb: Python's `doctest` module hides the prompts of other debuggers and of `input()`.

With `--pdb`:

- All tests run in one worker, whatever `--workers` says.
- Output from tests appears as it is written. It is not captured, so reporters do not include it.
- Quitting the debugger with `q` fails the current test and continues with the next one. Add `-x` to stop there instead.
- Ctrl-C ends the whole run, even at the prompt.
- Tryke needs a terminal, so the flag is an error in CI. It cannot be combined with `--watch`.

Without `--pdb`, a test that reaches `breakpoint()` hangs, because the prompt has no terminal to use.

Unlike pytest's `--pdb`, Tryke's does not open the debugger when a test fails.

## Parallel execution

Tryke runs tests in parallel by default. The worker count defaults to `min(test_count, cpu_count)`. Override with `-j` / `--workers`:

```bash
tryke test -j 4
```

### Distribution mode

By default, each test is its own work unit and can run on any worker (`--dist test`). Use `--dist` to control how tests are partitioned across workers:

```bash
tryke test --dist file    # All tests from a file go to one worker
tryke test --dist group   # Tests within a describe() group go to one worker
tryke test --dist test    # Each test is independent (default)
```

`file` mode is useful when tests share module-level state. `group` mode balances between parallelism and isolation within describe blocks.

See [concurrency](../concepts/concurrency.md) for details on the worker pool model.

## Project root

By default Tryke uses the current directory as the project root. Override with `--root`:

```bash
tryke test --root /path/to/project
```

The root determines where Tryke looks for `pyproject.toml`, test files, and the import graph.

## Filtering

See the [filtering guide](filtering.md) for `-k` expressions, `-m` tag filters, and how to combine them.

## Reporter format

Choose an output format with `--reporter`:

```bash
tryke test --reporter dot
tryke test --reporter json
```

See the [reporters guide](reporters.md) for all available formats.

## Server mode

Editor plugins get warm workers and cached discovery by spawning a persistent [tryke server](../concepts/client-server.md) and speaking JSON-RPC over its stdio. See the client/server concept doc for the protocol and integration model.
