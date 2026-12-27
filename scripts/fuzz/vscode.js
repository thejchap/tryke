// Feeds Tryke output to tryke-vscode's own runner and prints what it shows.
// Used by crates/tryke/tests/fuzz_editors.rs:
//
//   node vscode.js <plugin directory> <output file> <chunk size in bytes>
//
// Only the VS Code API and the Tryke process are replaced. The plugin needs its
// npm packages (`npm ci`), but VS Code does not have to be installed.

const childProcess = require("node:child_process");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const Module = require("node:module");
const path = require("node:path");
const { Readable } = require("node:stream");

const [plugin, output, chunkSize] = process.argv.slice(2);
const root = path.resolve("/project");

class TestMessage {
  static diff(message) {
    return new TestMessage(message);
  }
}
class MarkdownString {
  appendMarkdown() {}
  appendCodeblock() {}
}
const nothing = { dispose() {}, appendLine() {} };
const vscode = {
  TestMessage,
  MarkdownString,
  Location: class {},
  Position: class {},
  Range: class {},
  Uri: { file: (file) => file, parse: (uri) => uri },
  window: {
    createOutputChannel: () => nothing,
    createTextEditorDecorationType: () => nothing,
    onDidChangeVisibleTextEditors: () => nothing,
    visibleTextEditors: [],
  },
};

// Stands in for the Tryke process, delivering its output in small pieces the
// way a pipe can.
function* pieces() {
  const bytes = fs.readFileSync(output);
  const size = Number(chunkSize);
  for (let at = 0; at < bytes.length; at += size) {
    yield bytes.subarray(at, at + size);
  }
}
childProcess.spawn = () => {
  const stdout = Readable.from(pieces(), { objectMode: false });
  const tryke = Object.assign(new EventEmitter(), {
    stdout,
    stderr: Readable.from([]),
    kill: () => stdout.destroy(),
  });
  stdout.on("close", () => tryke.emit("close", 0));
  return tryke;
};

const load = Module._load;
Module._load = (request, ...rest) => (request === "vscode" ? vscode : load(request, ...rest));

const { buildSync } = require(path.join(path.resolve(plugin), "node_modules/esbuild"));
const entry = path.join(path.resolve(plugin), "src/directRunner.ts");
const built = buildSync({
  entryPoints: [entry],
  bundle: true,
  external: ["vscode"],
  format: "cjs",
  platform: "node",
  write: false,
});
const bundle = new Module(entry);
bundle._compile(built.outputFiles[0].text, entry);

const shown = {};
const show = (status) => (item) => {
  shown[item.id.replaceAll("\\", "/")] = status;
};
const testRun = {
  started() {},
  appendOutput() {},
  passed: show("passed"),
  failed: show("failed"),
  errored: show("failed"),
  skipped: show("skipped"),
};
// Every ID is known, so a result filed under the wrong one shows up as such.
const testMap = { get: (id) => ({ id }), keys: () => [] };
const config = {
  command: "tryke",
  python: null,
  mode: "direct",
  server: { logLevel: "info" },
  workers: null,
  failFast: false,
  maxfail: null,
  dist: null,
  markers: null,
  changed: "off",
  baseBranch: null,
  args: [],
};
const token = { onCancellationRequested: () => nothing };

bundle.exports.runDirect({}, testRun, testMap, config, root, token).then(
  () => process.stdout.write(JSON.stringify({ shown, error: null })),
  (error) => process.stdout.write(JSON.stringify({ shown, error: String(error) })),
);
