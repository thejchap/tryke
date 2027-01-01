//! JSON-RPC wire format spoken between the Rust runner and the long-lived
//! Python worker process at `python/tryke/worker.py`.
//!
//! Each struct in this module is one half of a message that flows over the
//! worker's stdin/stdout. A typical test cycle looks like:
//!
//! 1. `register_hooks`   — Rust side sends a [`RegisterHooksParams`] with a
//!    list of [`HookWire`] entries for one module. The worker stores the raw
//!    metadata on `Worker._hook_metadata` without importing the module yet;
//!    the import is deferred until the first test in that module actually
//!    runs, so collection stays cheap.
//! 2. `run_test`         — Rust sends one [`RunTestParams`] per test. On
//!    first touch of a module the worker imports it, then lazily builds a
//!    `HookExecutor` by looking up each hook name as an attribute of the
//!    imported module and reading its `per=test`/`per=scope` kind. Fixtures
//!    are resolved and injected before the test function runs.
//! 3. `finalize_hooks`   — after the last test in a module, Rust sends
//!    [`FinalizeHooksParams`] so `per="scope"` teardown runs.
//!
//! Watch and server mode pick up code changes by killing each worker
//! subprocess and respawning a fresh one (see
//! [`crate::pool::WorkerPool::restart_workers`]) — there is no `reload` RPC.
//! In-process `importlib.reload` is too brittle once classes/closures
//! captured under the old definitions are referenced from elsewhere; a
//! clean process is the only reliable way to drop that state.
//!
//! Because hooks are discovered statically by Ruff (not by importing), the
//! runner knows every `@fixture` name and every `Depends(...)` reference
//! before any Python code runs, and ships that as the wire payload. The
//! worker never needs to re-walk the AST itself.

use serde::{Deserialize, Serialize};
use tryke_types::{HookItem, TestItem};

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RPCRequestMethod {
    RegisterHooks,
    FinalizeHooks,
    RunTest,
    RunDoctest,
    Ping,
    StartDebugger,
}

#[derive(Debug, Serialize)]
pub struct RPCRequest {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: RPCRequestMethod,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct RPCResponse {
    pub id: u64,
    pub result: Option<serde_json::Value>,
    pub error: Option<RPCErrorDetail>,
}

#[derive(Debug, Deserialize)]
pub struct RPCErrorDetail {
    pub code: i32,
    pub message: String,
    #[serde(default)]
    pub traceback: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RunTestParams {
    pub module: String,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xfail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// For `@test.cases(...)` items, the label of the case to dispatch.
    /// The worker looks up `fn.__tryke_cases__[case_label]` and passes the
    /// stored kwargs when invoking the test function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_label: Option<String>,
}

/// Wire format for a single fixture sent to the Python worker.
///
/// Populated on the Rust side from a statically-discovered
/// [`tryke_types::HookItem`]. The Python worker ([`Worker._register_hooks`]
/// in `python/tryke/worker.py`) stores these verbatim and later resolves
/// each `name` to a real function by `getattr`-ing the imported module,
/// so the Python side never re-parses source.
///
/// Field notes:
///
/// - `name` — bare function name as written in source; the worker looks
///   this up as an attribute on the imported module.
/// - `per` — serialized [`tryke_types::FixturePer`] (`"test"` or `"scope"`);
///   controls fixture lifetime and, for `"scope"`, scheduling affinity.
/// - `groups` — `describe(...)` path the fixture was defined under, used
///   to scope fixture visibility to tests inside the same group chain.
/// - `depends_on` — function names extracted from `Depends(name)` in the
///   hook's parameter defaults. The worker uses this to build its DI
///   graph; unknown names become a runtime error when the fixture is
///   first requested.
/// - `line_number` — source line for diagnostics.
///
/// [`Worker._register_hooks`]: # "see python/tryke/worker.py"
#[derive(Debug, Clone, Serialize)]
pub struct HookWire {
    pub name: String,
    pub per: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    pub line_number: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegisterHooksParams {
    pub module: String,
    pub hooks: Vec<HookWire>,
}

impl RegisterHooksParams {
    /// Build the hook-registration payload for one test's module.
    #[must_use]
    pub fn for_test(test_item: &TestItem, hook_items: &[HookItem]) -> Self {
        let hooks = hook_items
            .iter()
            .filter(|hook| hook.module_path == test_item.module_path)
            .map(|hook| HookWire {
                name: hook.name.clone(),
                per: serde_json::to_value(hook.per)
                    .ok()
                    .and_then(|value| value.as_str().map(String::from))
                    .unwrap_or_default(),
                groups: hook.groups.clone(),
                depends_on: hook.depends_on.clone(),
                line_number: hook.line_number,
            })
            .collect();

        Self {
            module: test_item.module_path.clone(),
            hooks,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct FinalizeHooksParams {
    pub module: String,
}

#[derive(Debug, Serialize)]
pub struct RunDoctestParams {
    pub module: String,
    pub object_path: String,
}

/// Where a debugger can attach to a worker.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DebuggerAddress {
    pub host: String,
    pub port: u16,
    pub pid: u32,
}

pub use tryke_types::{AssertionWire, RunTestResultWire};

#[cfg(test)]
mod tests {
    use tryke_types::FixturePer;

    use super::*;

    #[test]
    fn register_hooks_params_for_test_filters_and_maps_module_hooks() {
        let test_item = TestItem {
            module_path: "tests.test_math".into(),
            ..TestItem::default()
        };
        let matching = HookItem {
            name: "database".into(),
            module_path: test_item.module_path.clone(),
            per: FixturePer::Scope,
            groups: vec!["math".into()],
            depends_on: vec!["connection".into()],
            line_number: Some(12),
        };
        let other = HookItem {
            name: "other".into(),
            module_path: "tests.test_other".into(),
            per: FixturePer::Test,
            groups: vec![],
            depends_on: vec![],
            line_number: None,
        };

        let params = RegisterHooksParams::for_test(&test_item, &[matching, other]);

        assert_eq!(params.module, test_item.module_path);
        assert_eq!(params.hooks.len(), 1);
        let hook = &params.hooks[0];
        assert_eq!(hook.name, "database");
        assert_eq!(hook.per, "scope");
        assert_eq!(hook.groups, ["math"]);
        assert_eq!(hook.depends_on, ["connection"]);
        assert_eq!(hook.line_number, Some(12));
    }
}
