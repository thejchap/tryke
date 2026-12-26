//! Random project edits, plus a small model of which tests each edit must
//! rerun.
//!
//! The model computes its answers from the generated imports rather than from
//! Tryke's parser or import graph, so a bug there cannot hide itself.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

use proptest::{collection::vec, prelude::*, sample::subsequence};

use crate::TestProject;

/// Every file a generated project may contain. `helper` exists both as a
/// module and as a package so that creating or deleting one can change what
/// `import helper` resolves to.
const FILES: [&str; 7] = [
    "helper.py",
    "helper/__init__.py",
    "pkg/__init__.py",
    "pkg/core.py",
    "pkg/test_pkg.py",
    "test_a.py",
    "test_b.py",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Import {
    Helper,
    Pkg,
    CoreFromPkg,
    RelativeCore,
    TestA,
}

impl Import {
    const ALL: [Self; 5] = [
        Self::Helper,
        Self::Pkg,
        Self::CoreFromPkg,
        Self::RelativeCore,
        Self::TestA,
    ];

    const fn statement(self) -> &'static str {
        match self {
            Self::Helper => "import helper",
            Self::Pkg => "import pkg",
            Self::CoreFromPkg => "from pkg import core",
            Self::RelativeCore => "from .core import VALUE",
            Self::TestA => "import test_a",
        }
    }

    /// The files this import may refer to. The first existing file in each
    /// group wins, which is Tryke's documented order: `name.py`, then
    /// `name/__init__.py`.
    const fn candidates(self, importer_in_pkg: bool) -> &'static [&'static [&'static str]] {
        match self {
            Self::Helper => &[&["helper.py", "helper/__init__.py"]],
            Self::Pkg => &[&["pkg/__init__.py"]],
            Self::CoreFromPkg => &[&["pkg/__init__.py"], &["pkg/core.py"]],
            Self::RelativeCore if importer_in_pkg => &[&["pkg/core.py"]],
            Self::RelativeCore => &[],
            Self::TestA => &[&["test_a.py"]],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Module {
        imports: Vec<Import>,
        tests: usize,
        /// Whether the file calls `importlib.import_module`, which makes
        /// Tryke rerun its tests on every change.
        dynamic: bool,
    },
    SyntaxError,
}

impl Source {
    /// Render Python source. `revision` keeps successive writes distinct.
    fn render(&self, revision: usize) -> String {
        let mut out = format!("VALUE = {revision}\n");
        match self {
            Self::SyntaxError => out.push_str("def broken(:\n"),
            Self::Module {
                imports,
                tests,
                dynamic,
            } => {
                out.push_str("from tryke import test\n");
                for import in imports {
                    out.push_str(import.statement());
                    out.push('\n');
                }
                if *dynamic {
                    out.push_str("import importlib\nimportlib.import_module('os')\n");
                }
                out.extend(
                    (0..*tests).map(|index| format!("\n@test\ndef t{index}():\n    pass\n")),
                );
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Write(&'static str, Source),
    Delete(&'static str),
}

impl Edit {
    #[must_use]
    pub const fn path(&self) -> &'static str {
        match self {
            Self::Write(path, _) | Self::Delete(path) => path,
        }
    }
}

/// The files that should exist after a sequence of edits.
#[derive(Debug, Clone, Default)]
pub struct ProjectModel {
    files: BTreeMap<&'static str, Source>,
    revision: usize,
}

impl ProjectModel {
    /// Apply `edits` to the model and to `project` on disk, and return the IDs
    /// of the tests that must rerun because of them.
    ///
    /// Tests are affected through imports as they were before the edits as
    /// well as after: deleting a helper must rerun the tests that used it.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be written or removed.
    pub fn apply(&mut self, project: &TestProject, edits: &[Edit]) -> io::Result<BTreeSet<String>> {
        let changed: BTreeSet<&'static str> = edits.iter().map(Edit::path).collect();
        let mut affected = self.affected_files(&changed);
        for edit in edits {
            match edit {
                Edit::Write(path, source) => {
                    self.revision += 1;
                    write_atomically(project, path, &source.render(self.revision))?;
                    self.files.insert(path, source.clone());
                }
                Edit::Delete(path) => {
                    if self.files.remove(path).is_some() {
                        project.remove_file(path)?;
                    }
                }
            }
        }
        affected.extend(self.affected_files(&changed));
        Ok(self.test_ids(|path| affected.contains(path)))
    }

    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// IDs of every test in the project.
    #[must_use]
    pub fn all_tests(&self) -> BTreeSet<String> {
        self.test_ids(|_| true)
    }

    fn test_ids(&self, include: impl Fn(&str) -> bool) -> BTreeSet<String> {
        self.files
            .iter()
            .filter(|(path, _)| include(path))
            .flat_map(|(path, source)| {
                let count = match source {
                    Source::Module { tests, .. } => *tests,
                    Source::SyntaxError => 0,
                };
                (0..count).map(move |index| format!("{path}::t{index}"))
            })
            .collect()
    }

    fn affected_files(&self, changed: &BTreeSet<&'static str>) -> BTreeSet<&'static str> {
        let mut affected = changed.clone();
        loop {
            let importers: Vec<&'static str> = self
                .files
                .iter()
                .filter(|(path, source)| {
                    !affected.contains(*path) && self.imports_any(path, source, &affected)
                })
                .map(|(path, _)| *path)
                .collect();
            if importers.is_empty() {
                break;
            }
            affected.extend(importers);
        }
        affected.extend(self.files.iter().filter_map(|(path, source)| {
            matches!(source, Source::Module { dynamic: true, .. }).then_some(*path)
        }));
        affected
    }

    fn imports_any(&self, path: &str, source: &Source, targets: &BTreeSet<&str>) -> bool {
        let Source::Module { imports, .. } = source else {
            return false;
        };
        imports
            .iter()
            .flat_map(|import| import.candidates(path.starts_with("pkg/")))
            .filter_map(|group| group.iter().find(|path| self.contains(path)))
            .any(|path| targets.contains(path))
    }
}

/// Write through a rename so a watcher never observes a half-written file.
fn write_atomically(project: &TestProject, path: &str, contents: &str) -> io::Result<()> {
    let temporary = project.write(Path::new(path).with_extension("tmp"), contents)?;
    fs::rename(&temporary, temporary.with_extension("py"))
}

fn source() -> impl Strategy<Value = Source> {
    prop_oneof![
        9 => (
            subsequence(Import::ALL.to_vec(), 0..=2),
            0..=2_usize,
            prop::bool::weighted(0.1),
        )
            .prop_map(|(imports, tests, dynamic)| Source::Module {
                imports,
                tests,
                dynamic,
            }),
        1 => Just(Source::SyntaxError),
    ]
}

/// One random write or deletion.
pub fn edit() -> impl Strategy<Value = Edit> {
    let path = prop::sample::select(FILES.to_vec());
    prop_oneof![
        3 => (path.clone(), source()).prop_map(|(path, source)| Edit::Write(path, source)),
        1 => path.prop_map(Edit::Delete),
    ]
}

/// The files a project starts with. May be empty.
pub fn initial_files() -> impl Strategy<Value = Vec<Edit>> {
    vec(
        (prop::sample::select(FILES.to_vec()), source())
            .prop_map(|(path, source)| Edit::Write(path, source)),
        0..=4,
    )
}
