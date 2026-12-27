//! Random project edits, plus a small model of which tests each edit must
//! rerun.
//!
//! The model computes its answers from the generated imports rather than from
//! Tryke's parser or import graph, so a bug there cannot hide itself.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
    time::{Duration, SystemTime},
};

use proptest::{collection::vec, prelude::*, sample::subsequence};

use crate::TestProject;

/// Every file an edit may write or delete. `helper` exists both as a module and
/// as a package so that creating or deleting one can change what
/// `import helper` resolves to.
const FILES: [&str; 8] = [
    "helper.py",
    "helper/__init__.py",
    "pkg/__init__.py",
    "pkg/core.py",
    "pkg/test_pkg.py",
    "spare/core.py",
    "test_a.py",
    "test_b.py",
];

/// Folders that may be moved to one another's place. Nothing imports `spare`
/// by name, so moving a package there breaks imports of it.
const FOLDERS: [&str; 3] = ["helper", "pkg", "spare"];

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
    /// group wins, in Python's order: a package before a module of the same
    /// name.
    const fn candidates(self) -> &'static [&'static [&'static str]] {
        match self {
            Self::Helper => &[&["helper/__init__.py", "helper.py"]],
            Self::Pkg => &[&["pkg/__init__.py"]],
            Self::CoreFromPkg => &[&["pkg/__init__.py"], &["pkg/core.py"]],
            // Depends on the importer's folder; see `imports_any`.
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
    /// Rename a folder, with every file in it.
    Move {
        from: &'static str,
        to: &'static str,
    },
}

impl Edit {
    /// The paths a file watcher reports. A move reports only the folders, not
    /// the files that went with them.
    #[must_use]
    pub fn paths(&self) -> Vec<&'static str> {
        match self {
            Self::Write(path, _) | Self::Delete(path) => vec![path],
            Self::Move { from, to } => vec![from, to],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedFile {
    source: Source,
    revision: usize,
}

/// The files that should exist after a sequence of edits.
#[derive(Debug, Clone, Default)]
pub struct ProjectModel {
    files: BTreeMap<String, SavedFile>,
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
    /// Returns an error if a file cannot be written, moved or removed.
    pub fn apply(&mut self, project: &TestProject, edits: &[Edit]) -> io::Result<BTreeSet<String>> {
        let before = self.clone();
        let mut changed = BTreeSet::new();
        for edit in edits {
            if let Edit::Write(path, _) | Edit::Delete(path) = edit {
                changed.insert((*path).to_owned());
            }
            if self.is_no_op(project, edit) {
                continue;
            }
            match edit {
                Edit::Write(path, source) => {
                    self.revision += 1;
                    let contents = source.render(self.revision);
                    write_atomically(project, path, &contents, self.revision)?;
                    let saved = SavedFile {
                        source: source.clone(),
                        revision: self.revision,
                    };
                    self.files.insert((*path).to_owned(), saved);
                }
                Edit::Delete(path) => {
                    self.files.remove(*path);
                    project.remove_file(path)?;
                }
                Edit::Move { from, to } => {
                    fs::rename(project.root().join(from), project.root().join(to))?;
                    self.files = std::mem::take(&mut self.files)
                        .into_iter()
                        .map(|(path, saved)| match path.split_once('/') {
                            Some((folder, name)) if folder == *from => {
                                (format!("{to}/{name}"), saved)
                            }
                            _ => (path, saved),
                        })
                        .collect();
                }
            }
        }
        // Compare whole projects rather than list the moved files: a folder
        // moved away and back within one batch has not changed.
        changed.extend(
            before
                .files
                .keys()
                .chain(self.files.keys())
                .filter(|path| before.files.get(*path) != self.files.get(*path))
                .cloned(),
        );

        if changed.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut affected = before.affected_files(&changed);
        affected.extend(self.affected_files(&changed));
        Ok(self.test_ids(|path| affected.contains(path)))
    }

    /// Whether `edit` would leave the project as it is, which produces no file
    /// event.
    #[must_use]
    pub fn is_no_op(&self, project: &TestProject, edit: &Edit) -> bool {
        match edit {
            Edit::Write(..) => false,
            Edit::Delete(path) => !self.files.contains_key(*path),
            // Systems disagree about replacing a folder, even an empty one.
            Edit::Move { from, to } => {
                !self.files.keys().any(|path| folder_of(path) == Some(from))
                    || project.root().join(to).exists()
            }
        }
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
            .flat_map(|(path, saved)| {
                let count = match saved.source {
                    Source::Module { tests, .. } => tests,
                    Source::SyntaxError => 0,
                };
                (0..count).map(move |index| format!("{path}::t{index}"))
            })
            .collect()
    }

    fn affected_files(&self, changed: &BTreeSet<String>) -> BTreeSet<String> {
        let mut affected = changed.clone();
        loop {
            let importers: Vec<String> = self
                .files
                .iter()
                .filter(|(path, saved)| {
                    !affected.contains(*path) && self.imports_any(path, &saved.source, &affected)
                })
                .map(|(path, _)| path.clone())
                .collect();
            if importers.is_empty() {
                break;
            }
            affected.extend(importers);
        }
        affected.extend(
            self.files
                .iter()
                .filter(|(_, saved)| matches!(saved.source, Source::Module { dynamic: true, .. }))
                .map(|(path, _)| path.clone()),
        );
        affected
    }

    fn imports_any(&self, path: &str, source: &Source, targets: &BTreeSet<String>) -> bool {
        let Source::Module { imports, .. } = source else {
            return false;
        };
        let is_target = |path: &str| self.files.contains_key(path) && targets.contains(path);
        imports.iter().any(|import| {
            if *import == Import::RelativeCore {
                return folder_of(path)
                    .is_some_and(|folder| is_target(&format!("{folder}/core.py")));
            }
            import
                .candidates()
                .iter()
                .filter_map(|group| group.iter().find(|path| self.files.contains_key(**path)))
                .any(|path| is_target(path))
        })
    }
}

fn folder_of(path: &str) -> Option<&str> {
    path.split_once('/').map(|(folder, _)| folder)
}

/// Write through a rename so a watcher never observes a half-written file.
///
/// Each revision gets its own modification time. Files written within one clock
/// tick could otherwise look identical once a move swaps them.
fn write_atomically(
    project: &TestProject,
    path: &str,
    contents: &str,
    revision: usize,
) -> io::Result<()> {
    let temporary = project.write(Path::new(path).with_extension("tmp"), contents)?;
    let seconds = 1_000_000_000 + u64::try_from(revision).map_err(io::Error::other)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&temporary)?
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))?;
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

/// One random write, deletion or folder move.
pub fn edit() -> impl Strategy<Value = Edit> {
    let path = prop::sample::select(FILES.to_vec());
    prop_oneof![
        3 => (path.clone(), source()).prop_map(|(path, source)| Edit::Write(path, source)),
        1 => path.prop_map(Edit::Delete),
        2 => subsequence(FOLDERS.to_vec(), 2).prop_shuffle().prop_map(|folders| Edit::Move {
            from: folders[0],
            to: folders[1],
        }),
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
