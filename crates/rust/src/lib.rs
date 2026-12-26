//! Rust ecosystem support for dependency-check-updates.
//!
//! Handles `Cargo.toml` parsing via `toml_edit` (format-preserving),
//! `crates.io` registry lookups, and Rust semver resolution.

#![warn(missing_docs)]

mod parser;
mod registry;

use std::path::Path;

use dependency_check_updates_core::manifest::{ManifestHandler, ParsedManifest};
use dependency_check_updates_core::{DcuError, ManifestKind, ManifestRef, PlannedUpdate};

use parser::CargoTomlManifest;
pub use registry::CratesIoRegistry;

/// Rust manifest handler for `Cargo.toml` files.
pub struct RustHandler;

impl ManifestHandler for RustHandler {
    fn parse(&self, text: &str, path: &Path) -> Result<ParsedManifest, DcuError> {
        let manifest = CargoTomlManifest::parse_in_dir(text, path.parent()).map_err(|e| {
            DcuError::ManifestParse {
                path: path.to_path_buf(),
                detail: e.to_string(),
            }
        })?;

        Ok(ParsedManifest {
            manifest_ref: ManifestRef {
                path: path.to_path_buf(),
                kind: ManifestKind::CargoToml,
            },
            dependencies: manifest.dependencies,
        })
    }

    fn apply_updates(&self, text: &str, updates: &[PlannedUpdate]) -> Result<String, DcuError> {
        let mut manifest = CargoTomlManifest::parse(text).map_err(|e| DcuError::PatchFailed {
            path: std::path::PathBuf::from("Cargo.toml"),
            detail: e.to_string(),
        })?;

        manifest
            .apply_updates(updates)
            .map(|edited| dependency_check_updates_core::restore_toml_line_endings(text, edited))
            .map_err(|e| DcuError::PatchFailed {
                path: std::path::PathBuf::from("Cargo.toml"),
                detail: e.to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dependency_check_updates_core::DependencySection;
    use dependency_check_updates_core::manifest::ManifestHandler;
    use rstest::rstest;
    use std::path::Path;

    #[rstest]
    // text, expected dependency count (None = parse must fail).
    #[case::valid("[dependencies]\nserde = \"1.0\"\n", Some(1))]
    #[case::invalid("invalid [[[toml", None)]
    fn rust_handler_parse_cases(#[case] text: &str, #[case] expected_dep_count: Option<usize>) {
        let handler = RustHandler;
        let result = handler.parse(text, Path::new("Cargo.toml"));
        match expected_dep_count {
            Some(n) => {
                let parsed = result.unwrap();
                assert_eq!(parsed.dependencies.len(), n);
                assert_eq!(parsed.manifest_ref.kind, ManifestKind::CargoToml);
            }
            None => assert!(result.is_err()),
        }
    }

    #[test]
    fn target_updates_match_original_requirements_and_keep_crlf() {
        let text = r#"[dependencies]
lib = "1.0" # shared
[target.'cfg(windows)'.dependencies]
lib = { version = "2.0", features = ["win"] }
[target.'cfg(unix)'.dependencies.lib]
version = "1.0" # unix
[target.'cfg(unix)'.build-dependencies]
lib = "2.0"
[target.x86_64-pc-windows-msvc.dev-dependencies]
lib = "4.0"
[target.'cfg(wasm)'.dependencies]
lib = { git = "https://example.org/lib", version = "1.0" }
inherited.workspace = true
"#
        .replace('\n', "\r\n");
        let parsed = RustHandler.parse(&text, Path::new("Cargo.toml")).unwrap();
        let entries: Vec<_> = parsed
            .dependencies
            .iter()
            .map(|dep| (dep.name.as_str(), dep.current_req.as_str(), dep.section))
            .collect();
        assert_eq!(
            entries,
            [
                ("lib", "1.0", DependencySection::Dependencies),
                ("lib", "2.0", DependencySection::Dependencies),
                ("lib", "1.0", DependencySection::Dependencies),
                ("lib", "2.0", DependencySection::BuildDependencies),
                ("lib", "4.0", DependencySection::DevDependencies),
            ]
        );
        let updates =
            [("1.0", "2.0"), ("2.0", "3.0"), ("1.0", "2.0")].map(|(from, to)| PlannedUpdate {
                name: "lib".into(),
                section: DependencySection::Dependencies,
                from: from.into(),
                to: to.into(),
            });
        let expected = text
            .replace("\"1.0\" #", "\"2.0\" #")
            .replace("\"2.0\", features", "\"3.0\", features");
        assert_eq!(
            RustHandler.apply_updates(&text, &updates).unwrap(),
            expected
        );
    }

    #[test]
    fn target_aliases_skip_private_and_unversioned_local_sources() {
        let text = r#"[target.'cfg(unix)'.dependencies]
renamed = { package = "lib", version = "1.0" }
private = { package = "lib", registry = "corp", version = "1.0" }
git = { package = "lib", git = "https://example.org/lib", version = "1.0" }
[target.'cfg(windows)'.dependencies.local]
package = "lib"
path = "../lib"
"#;
        let parsed = RustHandler.parse(text, Path::new("Cargo.toml")).unwrap();
        assert_eq!(parsed.dependencies.len(), 1);
        assert_eq!(parsed.dependencies[0].name, "lib");
        let update = PlannedUpdate {
            name: "lib".into(),
            section: DependencySection::Dependencies,
            from: "1.0".into(),
            to: "1.1".into(),
        };
        assert_eq!(
            RustHandler.apply_updates(text, &[update]).unwrap(),
            text.replacen("1.0", "1.1", 1)
        );
    }

    #[test]
    fn ambiguous_sources_or_plans_do_not_produce_an_edit() {
        let text = r#"[dependencies]
lib = "1.0"
[target.'cfg(unix)'.dependencies]
local = { package = "lib", version = "1.0", path = "../lib" }
"#;
        let updates = ["2.0", "3.0"].map(|to| PlannedUpdate {
            name: "lib".into(),
            section: DependencySection::Dependencies,
            from: "1.0".into(),
            to: to.into(),
        });
        for plan in [&updates[..1], &updates[..]] {
            assert!(matches!(
                RustHandler.apply_updates(text, plan),
                Err(DcuError::PatchFailed { .. })
            ));
        }
    }

    #[test]
    fn cargo_preserves_crlf() {
        let text = "[dependencies]\r\nserde = \"1.0\" # comment\r\n";
        let update = PlannedUpdate {
            name: "serde".into(),
            section: DependencySection::Dependencies,
            from: "1.0".into(),
            to: "1.1".into(),
        };
        assert_eq!(
            RustHandler.apply_updates(text, &[update]).unwrap(),
            text.replace("1.0", "1.1")
        );
    }

    #[test]
    fn rust_handler_apply_updates() {
        let handler = RustHandler;
        let text = "[dependencies]\nserde = \"1.0\"\n";
        let updates = vec![PlannedUpdate {
            name: "serde".to_owned(),
            section: DependencySection::Dependencies,
            from: "1.0".to_owned(),
            to: "2.0".to_owned(),
        }];
        let result = handler.apply_updates(text, &updates).unwrap();
        assert!(result.contains("\"2.0\""));
    }

    /// Covers the inner `CargoTomlManifest::parse(text).map_err(...)` arm of
    /// `apply_updates` (lib.rs lines 41-42). Invalid TOML routes through the
    /// `PatchFailed` mapper instead of `ManifestParse` because this is the
    /// patch path, not the initial parse path.
    #[test]
    fn rust_handler_apply_updates_invalid_toml_is_patch_failed() {
        let handler = RustHandler;
        let updates: Vec<PlannedUpdate> = Vec::new();
        let result = handler.apply_updates("not valid toml [[[", &updates);
        assert!(matches!(result, Err(DcuError::PatchFailed { .. })));
    }

    /// Covers the `manifest.apply_updates(updates).map_err(...)` arm of
    /// `apply_updates` (lib.rs lines 48-49). A `PlannedUpdate` whose `name`
    /// does not exist in the parsed document makes
    /// `CargoTomlManifest::apply_updates` return
    /// `CargoTomlError::DependencyNotFound`, which the handler maps to
    /// `DcuError::PatchFailed`.
    #[test]
    fn rust_handler_apply_updates_missing_dep_is_patch_failed() {
        let handler = RustHandler;
        let text = "[dependencies]\nserde = \"1.0\"\n";
        let updates = vec![PlannedUpdate {
            name: "nonexistent".to_owned(),
            section: DependencySection::Dependencies,
            from: "1.0".to_owned(),
            to: "2.0".to_owned(),
        }];
        let result = handler.apply_updates(text, &updates);
        assert!(matches!(result, Err(DcuError::PatchFailed { .. })));
    }
}
