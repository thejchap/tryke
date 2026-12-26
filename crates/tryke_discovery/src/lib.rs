mod source;

#[cfg(feature = "filesystem")]
mod filesystem;

#[cfg(feature = "filesystem")]
mod git;

#[cfg(feature = "filesystem")]
mod selection;

pub use source::{
    discover_file_from_source, parse_tests_from_source, resolve_import_candidate_groups,
};

#[cfg(feature = "filesystem")]
pub use filesystem::{
    ChangeImpact, CleanCacheReport, Discoverer, SchedulingHistory, build_change_set_ignore,
    clean_project_cache, discover, discover_from, discover_from_with_excludes,
    discover_from_with_options, files_in_folders,
};

#[cfg(feature = "filesystem")]
pub use git::resolve_changed_files;

#[cfg(feature = "filesystem")]
pub use selection::{DiscoveryOptions, DiscoverySelection};

#[cfg(feature = "filesystem")]
pub(crate) use source::path_to_module;
