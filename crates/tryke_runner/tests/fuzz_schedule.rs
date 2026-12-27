//! Plans random projects and checks what every plan must guarantee.
//!
//! See "fuzz tests" in `CONTRIBUTING.md` for running this and replaying
//! failures.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use proptest::{collection::vec, option, prelude::*, sample::select};
use tryke_runner::{DistMode, ScheduleOptions, WorkUnit, plan_work_units};
use tryke_testing::fuzz_config;
use tryke_types::{FixturePer, HookItem, TestItem, TestRunHistory};

const MODULES: [&str; 3] = ["test_a", "test_b", "test_c"];

/// `describe()` nesting. The second group shares its outer name with the third.
const GROUPS: [&[&str]; 4] = [&[], &["one"], &["one", "inner"], &["two"]];

#[derive(Debug, Clone)]
struct Case {
    test: TestItem,
    history: Option<TestRunHistory>,
    /// Whether `--changed-first` asks for this test.
    first: bool,
}

fn groups() -> impl Strategy<Value = Vec<String>> {
    select(GROUPS.to_vec()).prop_map(|groups| groups.iter().map(ToString::to_string).collect())
}

fn case() -> impl Strategy<Value = Case> {
    let history =
        (any::<bool>(), option::of(0..1000_u64)).prop_map(|(failed, millis)| TestRunHistory {
            failed,
            duration: millis.map(Duration::from_millis),
        });
    (
        select(MODULES.to_vec()),
        groups(),
        prop::bool::weighted(0.2),
        option::of(history),
        prop::bool::weighted(0.2),
    )
        .prop_map(|(module, groups, skipped, history, first)| Case {
            test: TestItem {
                module_path: module.to_owned(),
                file_path: Some(format!("{module}.py").into()),
                groups,
                skip: skipped.then(|| "skipped".to_owned()),
                ..TestItem::default()
            },
            history,
            first,
        })
}

fn hook() -> impl Strategy<Value = HookItem> {
    (
        select(MODULES.to_vec()),
        select(vec![FixturePer::Test, FixturePer::Scope]),
        groups(),
    )
        .prop_map(|(module, per, groups)| HookItem {
            name: "fixture".to_owned(),
            module_path: module.to_owned(),
            per,
            groups,
            depends_on: Vec::new(),
            line_number: None,
        })
}

fn index_of(test: &TestItem) -> Option<usize> {
    test.name.strip_prefix('t')?.parse().ok()
}

/// How many units hold a test that `belongs` accepts.
fn units_holding(units: &[WorkUnit], belongs: impl Fn(&TestItem) -> bool) -> usize {
    units
        .iter()
        .filter(|unit| unit.tests.iter().any(&belongs))
        .count()
}

proptest! {
    #![proptest_config(fuzz_config(4096))]

    #[test]
    fn plans_run_each_test_once_and_keep_fixtures_together(
        mut cases in vec(case(), 0..=12),
        hooks in vec(hook(), 0..=4),
        mode in select(vec![DistMode::Test, DistMode::File, DistMode::Group]),
    ) {
        for (index, case) in cases.iter_mut().enumerate() {
            case.test.name = format!("t{index}");
        }
        let tests: Vec<TestItem> = cases.iter().map(|case| case.test.clone()).collect();
        let history: HashMap<String, TestRunHistory> = cases
            .iter()
            .filter_map(|case| Some((case.test.id(), case.history?)))
            .collect();
        let first: HashSet<String> = cases
            .iter()
            .filter(|case| case.first)
            .map(|case| case.test.id())
            .collect();

        let options = ScheduleOptions { history: Some(&history), first: Some(&first) };
        let units = plan_work_units(tests, &hooks, mode, options).units;

        let planned: Vec<Vec<usize>> = units
            .iter()
            .map(|unit| unit.tests.iter().filter_map(index_of).collect())
            .collect();
        let mut every: Vec<usize> = planned.iter().flatten().copied().collect();
        every.sort_unstable();
        prop_assert_eq!(
            every, Vec::from_iter(0..cases.len()),
            "each test must be planned once: {:?}", planned
        );
        for unit in &planned {
            prop_assert!(!unit.is_empty(), "empty unit: {:?}", planned);
            prop_assert!(unit.is_sorted(), "a unit reordered its tests: {:?}", planned);
        }

        // A `per="scope"` fixture keeps one value on one worker.
        for hook in hooks.iter().filter(|hook| hook.per == FixturePer::Scope) {
            let holding = units_holding(&units, |test| {
                test.module_path == hook.module_path && test.groups.starts_with(&hook.groups)
            });
            prop_assert!(holding <= 1, "{:?} is split between units: {:?}", hook, planned);
        }
        for unit in &units {
            let needed: Vec<&HookItem> = hooks
                .iter()
                .filter(|hook| unit.tests.iter().any(|test| test.module_path == hook.module_path))
                .collect();
            prop_assert_eq!(unit.hooks.iter().collect::<Vec<_>>(), needed);
        }

        for module in MODULES {
            let in_module = |test: &TestItem| test.module_path == module;
            match mode {
                DistMode::File => prop_assert!(units_holding(&units, in_module) <= 1),
                DistMode::Group => {
                    for group in [None, Some("one"), Some("two")] {
                        let holding = units_holding(&units, |test| {
                            in_module(test) && test.groups.first().map(String::as_str) == group
                        });
                        prop_assert!(holding <= 1, "{:?} is split: {:?}", group, planned);
                    }
                }
                DistMode::Test => {
                    let shared = hooks
                        .iter()
                        .any(|hook| hook.per == FixturePer::Scope && hook.module_path == module);
                    if !shared {
                        prop_assert!(
                            units.iter().all(|unit| unit.tests.len() == 1
                                || !unit.tests.iter().any(in_module)),
                            "{} was grouped without a shared fixture: {:?}", module, planned
                        );
                    }
                }
            }
        }

        // Requested tests run first, then tests that failed last time.
        let ranks: Vec<(bool, bool)> = planned
            .iter()
            .map(|unit| {
                let runnable = || {
                    unit.iter().map(|&index| &cases[index]).filter(|case| case.test.skip.is_none())
                };
                let requested = runnable().any(|case| case.first);
                let failed =
                    runnable().any(|case| case.history.is_some_and(|record| record.failed));
                (!requested, !failed)
            })
            .collect();
        prop_assert!(ranks.is_sorted(), "urgent tests are not first: {:?}", planned);
    }
}
