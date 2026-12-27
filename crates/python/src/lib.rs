//! Python ecosystem support for dependency-check-updates.
//!
//! Handles `pyproject.toml` parsing via `toml_edit` (format-preserving),
//! `PyPI` registry lookups, and PEP 440 version resolution.

#![warn(missing_docs)]

mod parser;
mod registry;

use std::path::Path;

use dependency_check_updates_core::manifest::{ManifestHandler, ParsedManifest};
use dependency_check_updates_core::{
    DcuError, DependencySection, DependencySpec, ManifestKind, ManifestRef, PlannedUpdate,
    strip_range_prefix,
};
use pep440_rs::Version;

use parser::PyProjectManifest;
pub use registry::PyPiRegistry;

/// Python manifest handler for `pyproject.toml` files.
pub struct PythonHandler;

impl PythonHandler {
    /// Plan a single Python requirement without moving upper bounds or exclusions.
    /// Exact pins need a published release. Lower bounds keep their original precision.
    #[must_use]
    pub fn updated_requirement(dep: &DependencySpec, selected: &str) -> Option<String> {
        let req = dep.current_req.trim();
        let bare = strip_range_prefix(req);
        let prefix = &req[..req.len() - bare.len()];
        let poetry = matches!(
            dep.section,
            DependencySection::Dependencies | DependencySection::DevDependencies
        );
        // PEP 440 permits a single leading v. Keep its spelling in the output.
        let operator = prefix.strip_suffix(['v', 'V']).unwrap_or(prefix).trim_end();
        let exact = match operator {
            "==" => true,
            ">=" | "~=" => false,
            "" if poetry => true,
            "^" | "~" if poetry => false,
            _ => return None,
        };
        // Parsing just one version also rejects compound ranges and wildcard pins.
        let current = bare.parse::<Version>().ok()?;
        let candidate = selected.parse::<Version>().ok()?;
        let selected = selected.strip_prefix(['v', 'V']).unwrap_or(selected);
        // PEP 440 permits a local version label only in an exact pin.
        if candidate <= current || (!exact && selected.contains('+')) {
            return None;
        }
        let precision = current.release().len();
        let mut next = selected;
        if !exact && candidate.release().len() > precision {
            // Never drop a prerelease suffix or change an epoch by truncating it.
            if !selected.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return None;
            }
            let (end, _) = selected.match_indices('.').nth(precision - 1)?;
            next = &selected[..end];
            if next.parse::<Version>().ok()? <= current {
                return None;
            }
        }
        // The number of release components in ~= defines the implied upper bound.
        if operator == "~=" && (precision < 2 || candidate.release().len() < precision) {
            return None;
        }
        Some(format!("{prefix}{next}"))
    }
}

impl ManifestHandler for PythonHandler {
    fn parse(&self, text: &str, path: &Path) -> Result<ParsedManifest, DcuError> {
        let manifest = PyProjectManifest::parse(text).map_err(|e| DcuError::ManifestParse {
            path: path.to_path_buf(),
            detail: e.to_string(),
        })?;

        Ok(ParsedManifest {
            manifest_ref: ManifestRef {
                path: path.to_path_buf(),
                kind: ManifestKind::PyProjectToml,
            },
            dependencies: manifest.dependencies,
        })
    }

    fn apply_updates(&self, text: &str, updates: &[PlannedUpdate]) -> Result<String, DcuError> {
        let mut manifest = PyProjectManifest::parse(text).map_err(|e| DcuError::PatchFailed {
            path: std::path::PathBuf::from("pyproject.toml"),
            detail: e.to_string(),
        })?;

        Ok(dependency_check_updates_core::restore_toml_line_endings(
            text,
            manifest.apply_updates(updates),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dependency_check_updates_core::manifest::ManifestHandler;
    use rstest::rstest;
    use std::path::Path;

    #[rstest]
    #[case::exact("==1.2", "2.1.3", Some("==2.1.3"))]
    #[case::exact_v("==v1.2", "2.1.3", Some("==v2.1.3"))]
    #[case::single_prefix("== V1.2", "v2.1.3", Some("== V2.1.3"))]
    #[case::lower_bound_v(">=v1.2", "V2.1.3", Some(">=v2.1"))]
    #[case::exclude_v("!=v1.2", "2.1.3", None)]
    #[case::invalid_prefix("==vv1.2", "2.1.3", None)]
    #[case::exact_pre("== 1.2", "2.1.3rc1", Some("== 2.1.3rc1"))]
    #[case::exact_local("==1", "2.0+abc", Some("==2.0+abc"))]
    #[case::range_local(">=1.0", "2.0+abc", None)]
    #[case::same_minor(">=1.2", "1.2.3", None)]
    #[case::downgrade("==2.0", "1.9.9", None)]
    #[case::same_release("==1.2", "1.2.0", None)]
    #[case::no_pre_to_stable(">=1.2", "2.0.0rc1", None)]
    #[case::keep_compatible_precision("~=1.2.3", "2.0", None)]
    #[case::compatible("~=1.2", "2.1.3", Some("~=2.1"))]
    #[case::compound(">=1.2,<2", "1.3.2", None)]
    #[case::invalid("==1.2", "bad", None)]
    #[case::excluded("!=1.2", "2.0", None)]
    #[case::wildcard("==1.*", "2.0", None)]
    #[case::not_poetry("^1.2", "2.0", None)]
    fn pep508_update(
        #[case] current: &str,
        #[case] selected: &str,
        #[case] expected: Option<&str>,
    ) {
        let dep = DependencySpec {
            name: "wheel".into(),
            current_req: current.into(),
            section: DependencySection::BuildDependencies,
            path_version: None,
        };
        assert_eq!(
            PythonHandler::updated_requirement(&dep, selected).as_deref(),
            expected
        );
    }

    #[rstest]
    #[case("1.2", Some("2.1.3"))]
    #[case("^1.2", Some("^2.1"))]
    #[case("~1.2", Some("~2.1"))]
    #[case("!=1.2", None)]
    fn poetry_update(#[case] current: &str, #[case] expected: Option<&str>) {
        let text = format!("[tool.poetry.dependencies]\nwheel = '{current}'\n");
        let manifest = PyProjectManifest::parse(&text).unwrap();
        assert_eq!(
            PythonHandler::updated_requirement(&manifest.dependencies[0], "2.1.3").as_deref(),
            expected,
        );
    }

    /// Parse outcomes: a valid PEP 621 doc parses to one dep, invalid TOML
    /// fails. Same call shape → parametrize.
    #[rstest]
    #[case::valid_pep621(
        "[project]\nname = \"test\"\ndependencies = [\"requests>=2.28.0\"]\n",
        true
    )]
    #[case::invalid_toml("invalid [[[toml", false)]
    fn python_handler_parse_cases(#[case] text: &str, #[case] should_succeed: bool) {
        let handler = PythonHandler;
        let result = handler.parse(text, Path::new("pyproject.toml"));
        assert_eq!(result.is_ok(), should_succeed);
        if let Ok(parsed) = result {
            assert_eq!(parsed.dependencies.len(), 1);
            assert_eq!(parsed.manifest_ref.kind, ManifestKind::PyProjectToml);
        }
    }

    /// Covers the `PyProjectManifest::parse(...).map_err(...)` error path in
    /// `ManifestHandler::apply_updates` (lib.rs lines 40-43). Feeding invalid
    /// TOML forces the parser to fail, which the handler must wrap as
    /// `DcuError::PatchFailed`.
    #[test]
    fn python_handler_apply_updates_invalid_toml_returns_error() {
        let handler = PythonHandler;
        let result = handler.apply_updates("not valid [[[toml", &[]);
        assert!(result.is_err(), "invalid TOML must surface as PatchFailed");
        match result {
            Err(DcuError::PatchFailed { .. }) => {}
            other => panic!("expected DcuError::PatchFailed, got {other:?}"),
        }
    }

    #[test]
    fn python_handler_apply_updates_rewrites_version() {
        let handler = PythonHandler;
        let text = "[project]\nname = \"test\"\ndependencies = [\"requests>=2.28.0\"]\n";
        let updates = vec![PlannedUpdate {
            name: "requests".to_owned(),
            section: DependencySection::ProjectDependencies,
            from: ">=2.28.0".to_owned(),
            to: ">=2.31.0".to_owned(),
        }];
        let result = handler.apply_updates(text, &updates).unwrap();
        assert!(result.contains("requests>=2.31.0"));
    }
}
