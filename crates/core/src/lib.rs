//! Core domain types and orchestration for dependency-check-updates.
//!
//! Defines shared traits that each language crate implements:
//! - [`ManifestHandler`] — parse manifests and apply format-preserving updates
//! - [`Scanner`] — discover manifest files in a directory

#![warn(missing_docs)]

pub mod error;
pub mod http;
pub mod manifest;
pub mod metadata;
pub mod patch;
pub mod toml_decor;
pub mod types;
pub mod util;
pub mod version;
pub mod yaml_scan;

// Re-export commonly used types
pub use error::DcuError;
pub use http::{
    DEFAULT_MAX_CONCURRENT_REQUESTS, build_client, resolve_batch_concurrent, send_checked,
};
pub use manifest::{ManifestHandler, ParsedManifest, Scanner};
pub use metadata::MetadataCache;
pub use patch::{Patch, apply_byte_patches};
pub use toml_decor::{replace_string_preserving_decor, restore_toml_line_endings};
pub use types::{
    BumpType, DependencySection, DependencySpec, ManifestKind, ManifestRef, PlannedUpdate,
    ResolvedVersion, TargetLevel,
};
pub use util::{
    count_numeric_segments, is_version_ref, pad_to_three_segments, split_numeric_head,
    strip_range_prefix,
};
pub use version::{
    SelectableVersion, current_req_is_prerelease, highest_stable, parse_and_select, select_version,
};
pub use yaml_scan::scalar_value_bounds;
