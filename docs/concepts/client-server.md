# Client/server mode

Tryke can run as a persistent server that caches test discovery while using fresh Python worker processes for each logical run. A client — typically an editor plugin — spawns `tryke server` as a child process and speaks JSON-RPC over its stdin/stdout, the same model language servers use.

## Starting the server

```bash
tryke server
```

On startup, the server:

1. Prepares the worker pool
2. Runs initial test discovery
3. Starts watching the filesystem for changes

It then reads requests from stdin and writes responses and notifications to stdout. Closing stdin shuts the server down cleanly.

## Protocol

The server speaks JSON-RPC 2.0 over stdin/stdout with newline-delimited messages: one JSON object per line, terminated by `\n`. This is *not* LSP's `Content-Length`-header framing — plugins should split on newlines, not parse content-length headers.

### Request/response

```json
{"jsonrpc": "2.0", "id": 1, "method": "ping"}
{"jsonrpc": "2.0", "id": 1, "result": "pong"}
```

### Available methods

| Method | Description |
|--------|-------------|
| `initialize` | Returns the server `version` and its optional `capabilities` |
| `ping` | Liveness check, returns `"pong"` |
| `discover` | Re-scan for tests, returns the test list |
| `did_change` | Client-initiated change signal; refreshes discovery before the next `run` |
| `run` | Execute tests with optional filters, streams results |
| `cancel` | Stop one queued or running run by `run_id` |

### Errors

Every message gets a reply, and none of these stop the server:

| Code | Meaning |
|------|---------|
| `-32700` | The message is not valid JSON or not valid UTF-8. The reply's `id` is `null` |
| `-32600` | The message is JSON but not a request |
| `-32601` | The method does not exist |
| `-32602` | The parameters are invalid, such as a `run` with a `filter` that cannot be parsed. No tests run |
| `-32000` | The debugger of a `debug` run could not start. No tests run |

### Capabilities

`initialize` is optional and can be sent at any time. Use it to check for features that older servers lack:

```json
{"jsonrpc": "2.0", "id": 1, "method": "initialize"}
{"jsonrpc": "2.0", "id": 1, "result": {"version": "0.0.31", "capabilities": {"cancel": true, "debug": true}}}
```

Servers up to 0.0.30 answer with error `-32601` (method not found). Treat that, or a missing capability, as unsupported.

### Cancelling a run

```json
{"jsonrpc": "2.0", "id": 3, "method": "cancel", "params": {"run_id": "r1"}}
{"jsonrpc": "2.0", "id": 3, "result": {"accepted": true}}
```

`accepted` is `false` when no queued or running run has that ID. The `run` request still gets its response, and its result says how the run ended: `cancelled` is `true` if it was stopped, and `summary` counts only the tests that finished. `run_complete` carries the same `cancelled` field.

Cancelling interrupts the running tests with `KeyboardInterrupt` and runs their fixture teardown, for both `per="test"` and `per="scope"` fixtures. A worker that has not finished after 2 seconds is killed, and any teardown left is skipped. On Windows, workers are killed at once and teardown does not run. The `run` response arrives once those workers are gone. Other runs and the server itself are not affected. A `run` whose `run_id` is still in use is rejected.

### Debugging a run

Add `"debug": true` to a `run` request to debug its tests with [debugpy](https://github.com/microsoft/debugpy). Check the `debug` capability first, because older servers ignore the field and run the tests normally.

```json
{"jsonrpc": "2.0", "id": 4, "method": "run", "params": {"run_id": "r2", "tests": ["test_math.py::adds"], "debug": true}}
{"jsonrpc": "2.0", "method": "debug_ready", "params": {"run_id": "r2", "adapter": "debugpy", "host": "127.0.0.1", "port": 54321, "pid": 4242}}
```

When `debug_ready` arrives, connect a Debug Adapter Protocol client to `host` and `port` and send an `attach` request. No test module is imported until the client has sent `configurationDone`, so breakpoints in import-time code work too. `pid` is the process that runs the tests.

- The selected tests run one at a time in a single new process, whatever `--workers` says.
- There is no time limit on attaching or on a pause. Other runs wait in the queue until the debug run ends.
- `cancel` works while the run waits for a debugger and while it is paused at a breakpoint.
- If the debugger disconnects, the remaining tests finish without it. If the debugged process exits, they are reported as errors.
- If no test matches, the run ends normally without `debug_ready`.
- Closing the server's stdin cancels debug runs. Other accepted runs still finish.
- Python processes that a test starts are not debugged.

### Streaming notifications

During a test run, the server emits notifications (no `id` field) interleaved with responses on stdout:

```json
{"jsonrpc": "2.0", "method": "run_start", "params": {"tests": [...]}}
{"jsonrpc": "2.0", "method": "test_complete", "params": {"result": {...}}}
{"jsonrpc": "2.0", "method": "run_complete", "params": {"summary": {...}}}
```

File changes trigger a `discover_complete` notification with the updated test list.

### Debugging by hand

Because the transport is plain stdio, you can poke the server from a shell:

```bash
printf '{"jsonrpc":"2.0","id":1,"method":"ping"}\n' | tryke server
```

The server answers on stdout and exits when the pipe closes.

## Filesystem watching

The server watches all `.py` files in the project (respecting `.gitignore`) with a 50ms debounce. When files change:

1. The batch is dedup'd against each path's last-seen `(mtime, size)` so editor tail events that don't actually change the file (metadata fsync, swap-file cleanup, format-on-save with identical output) are dropped before any work happens
2. The import graph is incrementally updated
3. A `discover_complete` notification is emitted

If the operating system drops file events during a very large burst of changes, the server rediscovers the whole project and `discover_complete` lists every test.

File changes only update discovery. Every `run` request starts fresh worker subprocesses regardless of whether source files changed, so repeated runs also re-execute import-time code in brand-new Python interpreters.

## Editor integration

Server mode is designed for editor plugins. Two official integrations exist:

- **Neovim**: [neotest-tryke](https://github.com/thejchap/neotest-tryke)
- **VS Code**: [tryke-vscode](https://github.com/thejchap/tryke-vscode)

A typical workflow:

1. The editor plugin spawns `tryke server` as a child process and owns its stdio
2. The plugin sends a `discover` request to populate the test explorer
3. When you run a test, the plugin sends a `run` request
4. Results stream back as `test_complete` notifications for real-time progress
5. File changes automatically update the test list via `discover_complete`
6. On editor exit, the plugin closes the server's stdin (or kills the child) to stop it

See the [editor integration guide](../guides/editor-integration.md) for setup instructions.

## Why server mode

Without the server, every `tryke test` invocation pays for Python startup and test discovery. With a long-lived server:

- **Every run is isolated** — fresh Python processes re-execute imports and cannot leak module state from an earlier run
- **Discovery is cached** — only changed files are re-scanned
