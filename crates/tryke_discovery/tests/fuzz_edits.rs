//! Applies random edits to a project and checks that incremental discovery
//! selects the right tests and stays identical to a fresh scan.
//!
//! See "fuzz tests" in `CONTRIBUTING.md` for longer runs and replaying
//! failures.

use std::{collections::BTreeSet, path::PathBuf};

use proptest::{
    collection::vec,
    prelude::*,
    test_runner::{FileFailurePersistence, RngSeed},
};
use tryke_discovery::Discoverer;
use tryke_testing::{
    TestProject,
    edits::{Edit, ProjectModel, edit, initial_files},
};
use tryke_types::TestItem;

#[derive(Debug, Clone)]
enum Step {
    /// Files saved together, as one watch batch.
    Edit(Vec<Edit>),
    /// Pressing enter in watch mode.
    Rescan,
    /// Quitting and starting again with the same on-disk cache.
    Restart,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => vec(edit(), 1..=3).prop_map(Step::Edit),
        1 => Just(Step::Rescan),
        1 => Just(Step::Restart),
    ]
}

type Graph = Vec<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)>;

fn graph(discoverer: &Discoverer) -> Graph {
    discoverer
        .import_graph_summary()
        .into_iter()
        .map(|entry| (entry.file, entry.imports, entry.imported_by))
        .collect()
}

fn ids(tests: &[TestItem]) -> BTreeSet<String> {
    tests
        .iter()
        .map(|test| test.id().replace('\\', "/"))
        .collect()
}

proptest! {
    // Environment variables such as `PROPTEST_CASES` override these values.
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(0),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn incremental_discovery_matches_fresh_scan(
        initial in initial_files(),
        steps in vec(step(), 1..=12),
    ) {
        let project = TestProject::new()?;
        let cache = tempfile::tempdir()?;
        let open = || {
            let mut discoverer = Discoverer::from_parts(
                project.root(),
                vec![project.root().to_path_buf()],
                &[],
                Some(cache.path()),
            );
            discoverer.rediscover();
            discoverer
        };

        let mut model = ProjectModel::default();
        model.apply(&project, &initial)?;
        let mut incremental = open();

        for (index, step) in steps.iter().enumerate() {
            match step {
                Step::Edit(edits) => {
                    let expected = model.apply(&project, edits)?;
                    let paths: Vec<PathBuf> = edits
                        .iter()
                        .map(|edit| project.root().join(edit.path()))
                        .collect();
                    let impact = incremental.apply_changes(&paths);
                    prop_assert_eq!(
                        ids(&impact.affected_tests),
                        expected,
                        "wrong tests selected after step {}: {:?}",
                        index,
                        step
                    );
                }
                Step::Rescan => {
                    incremental.rediscover();
                }
                Step::Restart => incremental = open(),
            }

            let fresh_cache = tempfile::tempdir()?;
            let mut fresh = Discoverer::from_parts(
                project.root(),
                vec![project.root().to_path_buf()],
                &[],
                Some(fresh_cache.path()),
            );
            fresh.rediscover();
            prop_assert_eq!(ids(&fresh.tests()), model.all_tests());
            prop_assert_eq!(
                incremental.tests(),
                fresh.tests(),
                "tests differ from a fresh scan after step {}: {:?}",
                index,
                step
            );
            prop_assert_eq!(
                graph(&incremental),
                graph(&fresh),
                "import graph differs from a fresh scan after step {}: {:?}",
                index,
                step
            );
        }
    }
}
