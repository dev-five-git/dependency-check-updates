//! Package.json parsing and dependency collection.

use dependency_check_updates_core::{DependencySection, DependencySpec};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde_json::Value;

#[derive(serde::Deserialize)]
pub(crate) struct JsonString<'a>(#[serde(borrow)] pub(crate) std::borrow::Cow<'a, str>);

/// Sections to collect dependencies from in a package.json.
pub const DEPENDENCY_SECTIONS: &[(DependencySection, &str)] = &[
    (DependencySection::Dependencies, "dependencies"),
    (DependencySection::DevDependencies, "devDependencies"),
    (DependencySection::PeerDependencies, "peerDependencies"),
    (
        DependencySection::OptionalDependencies,
        "optionalDependencies",
    ),
];

// Borrow string keys and requirements until a name passes the filter. Use
// the same JSON reader at both levels so the nesting limit still applies.
enum Selection<'a> {
    Manifest(&'a dyn Fn(&str) -> bool),
    Dependencies(&'a dyn Fn(&str) -> bool),
}

impl<'de> DeserializeSeed<'de> for Selection<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Selection<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        let mut selected = serde_json::Map::new();
        while let Some(JsonString(key)) = map.next_key()? {
            // Leave serde_json's special object keys to its Value deserializer.
            if key.starts_with("$serde_json::") {
                return Err(serde::de::Error::custom("reserved JSON key"));
            }
            if let Self::Dependencies(keep) = self
                && !keep(&key)
            {
                // Validate excluded strings too, including Unicode escapes.
                map.next_value::<JsonString>()?;
                continue;
            }
            let value = if let Self::Manifest(keep) = self
                && DEPENDENCY_SECTIONS.iter().any(|&(_, name)| key == name)
            {
                map.next_value_seed(Self::Dependencies(keep))?
            } else {
                map.next_value()?
            };
            selected.insert(key.into_owned(), value);
        }
        Ok(Value::Object(selected))
    }
}

/// Decode package metadata and only the selected dependency names. The
/// predicate must give the same result for repeated occurrences of a name.
///
/// # Errors
/// Returns the standard JSON error for an invalid manifest.
pub fn parse_filtered_package_json(
    text: &str,
    keep: &dyn Fn(&str) -> bool,
) -> serde_json::Result<Value> {
    let mut reader = serde_json::Deserializer::from_str(text);
    if let Ok(value) = Selection::Manifest(keep).deserialize(&mut reader)
        && reader.end().is_ok()
    {
        return Ok(value);
    }
    // Keep non-string and unusual shapes, duplicate keys and error positions
    // consistent with the unfiltered parser.
    let mut json: Value = serde_json::from_str(text)?;
    for &(_, section) in DEPENDENCY_SECTIONS {
        if let Some(map) = json.get_mut(section).and_then(Value::as_object_mut) {
            map.retain(|name, _| keep(name));
        }
    }
    Ok(json)
}

/// A parsed package.json file.
#[derive(Debug)]
pub struct PackageJsonManifest {
    /// All collected dependency specs.
    pub dependencies: Vec<DependencySpec>,
}

impl PackageJsonManifest {
    /// Parse a package.json from raw text.
    ///
    /// # Errors
    ///
    /// Returns an error if the text is not valid JSON.
    pub fn parse(text: &str) -> Result<Self, PackageJsonError> {
        let parsed: Value =
            serde_json::from_str(text).map_err(|e| PackageJsonError::ParseFailed(e.to_string()))?;

        let dependencies = dependencies_from_json(parsed);

        Ok(Self { dependencies })
    }
}

/// Collect npm dependencies from an already decoded `package.json`.
/// Consume its maps to reuse package names and requirements in source order.
#[must_use]
pub fn dependencies_from_json(root: Value) -> Vec<DependencySpec> {
    dependencies_from_json_filtered(root, None)
}

/// Skip unselected package names before checking ranges. Allocate only for
/// matches when the caller supplied a filter, preserving section and key order.
#[must_use]
pub fn dependencies_from_json_filtered(
    mut root: Value,
    filter: Option<&dyn Fn(&str) -> bool>,
) -> Vec<DependencySpec> {
    let mut deps = Vec::new();
    if filter.is_none() {
        deps.reserve_exact(
            DEPENDENCY_SECTIONS
                .iter()
                .filter_map(|(_, key)| root.get(key).and_then(Value::as_object))
                .map(serde_json::Map::len)
                .sum(),
        );
    }

    for &(section, key) in DEPENDENCY_SECTIONS {
        if let Some(Value::Object(map)) = root.get_mut(key).map(Value::take) {
            for (name, value) in map {
                if let Value::String(current_req) = value
                    && filter.is_none_or(|keep| keep(&name))
                    && is_version_spec(&current_req)
                {
                    deps.push(DependencySpec {
                        name,
                        current_req,
                        section,
                        path_version: None,
                    });
                }
                // Non-string values (object form like { "version": "^1.0" }) are skipped.
            }
        }
    }

    deps
}

/// Only registry semver specs participate in version selection. A digit in a
/// git ref, a tarball path or a dist-tag is not a package version.
fn is_version_spec(value: &str) -> bool {
    let spec = value.trim();
    // Most manifests use plain dotted numbers or a single caret/tilde.
    // Avoid building an npm range for these straightforward versions.
    let numeric = spec.strip_prefix(['^', '~', '=']).unwrap_or(spec);
    if numeric.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return numeric
            .split('.')
            .enumerate()
            .all(|(i, part)| i < 3 && !part.is_empty());
    }
    !matches!(spec, "" | "*" | "x" | "X")
        && !spec.contains(['/', '\\', ':', '#', '@'])
        && node_semver::Range::parse(spec).is_ok()
}

/// Errors from package.json parsing.
#[derive(Debug, thiserror::Error)]
pub enum PackageJsonError {
    #[error("failed to parse package.json: {0}")]
    ParseFailed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn filtering_during_decode_preserves_metadata_order_and_last_values() {
        let text = r#"{
            "name":"pkg","version":"1.2.3","packageManager":"pnpm@9.0.0",
            "dependencies":{"obsolete":"0"},
            "\u0064ependencies":{"skip":"1","lib-z":"^0","lib-a":"1","\u006cib-z":"\u005e2"},
            "optionalDependencies":{"lib-t":"file:local","skip":"4"},
            "devDependencies":{"lib-t":"3","skip":"4"},
            "peerDependencies":{"lib-a":"~1","skip":"4"}
        }"#;
        let value = parse_filtered_package_json(text, &|key| key.starts_with("lib-")).unwrap();
        assert_eq!(value["name"], "pkg");
        assert_eq!(value["version"], "1.2.3");
        assert_eq!(value["packageManager"], "pnpm@9.0.0");
        for (_, key) in DEPENDENCY_SECTIONS {
            assert!(value[key].get("skip").is_none());
        }
        let deps = dependencies_from_json(value);
        let pairs: Vec<_> = deps
            .iter()
            .map(|d| (d.name.as_str(), d.current_req.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("lib-z", "^2"),
                ("lib-a", "1"),
                ("lib-t", "3"),
                ("lib-a", "~1")
            ]
        );
    }

    #[test]
    fn selection_decodes_retained_objects_without_restarting_the_manifest() {
        let text = r#"{"dependencies":{"skip":"1","lib":{"version":"2"}}}"#;
        let mut reader = serde_json::Deserializer::from_str(text);
        let selected = Selection::Manifest(&|key| key == "lib")
            .deserialize(&mut reader)
            .unwrap();
        reader.end().unwrap();
        assert_eq!(
            selected,
            serde_json::json!({"dependencies":{"lib":{"version":"2"}}})
        );
    }

    #[test]
    fn filtered_decode_matches_json_validation_and_non_string_semantics() {
        for text in [
            r#"{"dependencies":{"x":"1","skip":false,"y":"2","x":null}}"#,
            r#"{"dependencies":{"x":"1"},"dependencies":[]}"#,
            r#"{"dependencies":{"x":"1","skip":{}},"dependencies":{"x":"2","skip":"3"}}"#,
            r#"{"dependencies":{"$serde_json::private::RawValue":"{\"x\":\"2\"}"}}"#,
            r#"{"dependencies":{"skip":"\ud800"}}"#,
            r#"{"dependencies":{"skip":1e999}}"#,
            r#"{"dependencies":{"skip":"1"}}" trailing"#,
            r#"{"dependencies":{"skip":"1"}"#,
            "[]",
            "null",
        ] {
            let keep = |s: &str| s != "skip";
            let result = parse_filtered_package_json(text, &keep);
            match serde_json::from_str::<Value>(text) {
                Ok(original) => {
                    let expected = dependencies_from_json_filtered(original, Some(&keep));
                    let actual = dependencies_from_json(result.unwrap());
                    let rows = |deps: Vec<DependencySpec>| {
                        deps.into_iter()
                            .map(|dep| (dep.section, dep.name, dep.current_req))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(rows(actual), rows(expected), "{text}");
                }
                Err(error) => {
                    assert_eq!(result.unwrap_err().to_string(), error.to_string(), "{text}");
                }
            }
        }
    }

    #[test]
    fn filtered_names_reuse_the_same_section_order_and_registry_rules() {
        let json: Value = serde_json::from_str(
            r#"{
            "devDependencies":{"lib":"^2.0.0","lib-path":"file:./pkg.tgz"},
            "dependencies":{"other":"3.0.0","lib":"0","\u006cib":">=1 <2","lib-x":"workspace:*"},
            "peerDependencies":{"lib":false,"lib-end":"~1.2.0"}
        }"#,
        )
        .unwrap();
        let rejected = dependencies_from_json_filtered(json.clone(), Some(&|_| false));
        assert_eq!(rejected.capacity(), 0);
        let deps = dependencies_from_json_filtered(json, Some(&|name| name.starts_with("lib")));
        let actual: Vec<_> = deps
            .iter()
            .map(|dep| (dep.name.as_str(), dep.current_req.as_str(), dep.section))
            .collect();
        assert_eq!(
            actual,
            [
                ("lib", ">=1 <2", DependencySection::Dependencies),
                ("lib", "^2.0.0", DependencySection::DevDependencies),
                ("lib-end", "~1.2.0", DependencySection::PeerDependencies),
            ]
        );
    }

    #[rstest]
    // JSON in which a single dependency section is populated. Verifies every
    // collected entry's `(name, current_req, section)` triple against the
    // expected first-entry fields and overall count.
    #[case::dependencies(
        r#"{
  "name": "test",
  "dependencies": {
    "react": "^18.2.0",
    "react-dom": "^18.2.0"
  }
}"#,
        2,
        "react",
        "^18.2.0",
        DependencySection::Dependencies
    )]
    #[case::dev_dependencies(
        r#"{
  "devDependencies": {
    "typescript": "^5.0.0",
    "eslint": "^8.0.0"
  }
}"#,
        2,
        "typescript",
        "^5.0.0",
        DependencySection::DevDependencies
    )]
    #[case::peer_dependencies(
        r#"{
  "peerDependencies": {
    "react": "^17.0.0 || ^18.0.0"
  }
}"#,
        1,
        "react",
        "^17.0.0 || ^18.0.0",
        DependencySection::PeerDependencies
    )]
    #[case::optional_dependencies(
        r#"{
  "optionalDependencies": {
    "fsevents": "^2.3.0"
  }
}"#,
        1,
        "fsevents",
        "^2.3.0",
        DependencySection::OptionalDependencies
    )]
    fn parses_single_section(
        #[case] json: &str,
        #[case] expected_count: usize,
        #[case] first_name: &str,
        #[case] first_req: &str,
        #[case] section: DependencySection,
    ) {
        let manifest = PackageJsonManifest::parse(json).unwrap();
        assert_eq!(manifest.dependencies.len(), expected_count);
        assert_eq!(manifest.dependencies[0].name, first_name);
        assert_eq!(manifest.dependencies[0].current_req, first_req);
        assert_eq!(manifest.dependencies[0].section, section);
    }

    #[test]
    fn test_all_sections_mixed() {
        let json = r#"{
  "dependencies": { "react": "^18.0.0" },
  "devDependencies": { "typescript": "^5.0.0" },
  "peerDependencies": { "vue": "^3.0.0" },
  "optionalDependencies": { "fsevents": "^2.3.0" }
}"#;
        let manifest = PackageJsonManifest::parse(json).unwrap();
        assert_eq!(manifest.dependencies.len(), 4);

        let sections: Vec<_> = manifest.dependencies.iter().map(|d| d.section).collect();
        assert!(sections.contains(&DependencySection::Dependencies));
        assert!(sections.contains(&DependencySection::DevDependencies));
        assert!(sections.contains(&DependencySection::PeerDependencies));
        assert!(sections.contains(&DependencySection::OptionalDependencies));
    }

    #[rstest]
    #[case::empty_dependencies(r#"{ "dependencies": {} }"#)]
    #[case::missing_dependencies_key(r#"{ "name": "test", "version": "1.0.0" }"#)]
    fn no_dependencies_collected(#[case] json: &str) {
        let manifest = PackageJsonManifest::parse(json).unwrap();
        assert!(manifest.dependencies.is_empty());
    }

    #[test]
    fn test_scoped_packages() {
        let json = r#"{
  "dependencies": {
    "@types/react": "^18.0.0",
    "@babel/core": "^7.20.0",
    "@scope/nested-pkg": "^1.0.0"
  }
}"#;
        let manifest = PackageJsonManifest::parse(json).unwrap();
        assert_eq!(manifest.dependencies.len(), 3);
        assert_eq!(manifest.dependencies[0].name, "@types/react");
        assert_eq!(manifest.dependencies[1].name, "@babel/core");
        assert_eq!(manifest.dependencies[2].name, "@scope/nested-pkg");
    }

    #[rstest]
    // JSON containing one resolvable spec plus various skipped specs.
    // Only the named survivor remains after parsing.
    #[case::workspace_protocol(
        r#"{
  "dependencies": {
    "my-lib": "workspace:*",
    "my-other": "workspace:^1.0.0",
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::npm_alias(
        r#"{
  "dependencies": {
    "my-react": "npm:react@^18.0.0",
    "lodash": "^4.17.0"
  }
}"#,
        "lodash"
    )]
    #[case::git_url(
        r#"{
  "dependencies": {
    "my-fork": "git+https://github.com/user/repo.git",
    "other-fork": "github:user/repo",
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::file_and_link(
        r#"{
  "dependencies": {
    "local-pkg": "file:../local-pkg",
    "linked": "link:../linked",
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::object_form(
        r#"{
  "dependencies": {
    "complex": { "version": "^1.0.0", "optional": true },
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::latest_and_wildcard(
        r#"{
  "dependencies": {
    "always-new": "latest",
    "any": "*",
    "x-any": "x",
    "X-any": "X",
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::http_url(
        r#"{
  "dependencies": {
    "tarball-pkg": "https://example.com/pkg.tgz",
    "http-pkg": "http://example.com/pkg.tgz",
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::whitespace_led_protocols(
        r#"{
  "dependencies": {
    "ws-workspace": " workspace:*",
    "ws-npm": "  npm:react@^18.0.0",
    "ws-git": "   git+https://github.com/user/repo.git",
    "ws-github": " github:user/repo",
    "ws-http": "  https://example.com/pkg.tgz",
    "ws-file": " file:../local",
    "ws-link": "  link:../linked",
    "react": "^18.0.0"
  }
}"#,
        "react"
    )]
    #[case::pnpm_catalog_yarn_portal_patch(
        r#"{
   "dependencies": {
     "pnpm-dep": "catalog:react",
     "yarn-portal": "portal:../local-pkg",
     "yarn-patch": "patch:left-pad@1.0.0#./p.patch",
     "react": "^18.0.0"
   }
}"#,
        "react"
    )]
    #[case::npm_git_host_shortcuts(
        r#"{
    "dependencies": {
      "bitbucket-fork": "bitbucket:user/repo",
      "gitlab-fork": "gitlab:user/repo",
      "gist-fork": "gist:abc123def456",
      "react": "^18.0.0"
    }
}"#,
        "react"
    )]
    fn skips_unresolvable_specs(#[case] json: &str, #[case] survivor: &str) {
        let manifest = PackageJsonManifest::parse(json).unwrap();
        assert_eq!(manifest.dependencies.len(), 1);
        assert_eq!(manifest.dependencies[0].name, survivor);
    }

    #[rstest]
    #[case("../vendor/is-number-1.0.0.tgz")]
    #[case(r".\vendor\lib-1.0.0.tgz")]
    #[case("jonschlinkert/is-number#v1.0.0")]
    #[case("1owner/pkg")]
    #[case("next-1")]
    #[case("v1.0.0.tgz")]
    #[case("1.0.0.tgz")]
    #[case("1.0.0.1")]
    #[case("^1..0")]
    fn ignores_non_registry_versions_with_digits(#[case] spec: &str) {
        assert!(!is_version_spec(spec));
    }

    #[test]
    fn test_range_prefixes_collected() {
        let json = r#"{
  "dependencies": {
    "a": "^1.0.0",
    "b": "~1.0.0",
    "c": ">=1.0.0",
    "d": "*",
    "e": "latest",
    "f": "1.0.0",
    "g": "1.x",
    "h": ">=1.0.0 <2.0.0"
  }
}"#;
        let manifest = PackageJsonManifest::parse(json).unwrap();
        // `*` and `latest` are filtered out as unresolvable always-newest specs.
        assert_eq!(manifest.dependencies.len(), 6);
        let names: Vec<_> = manifest
            .dependencies
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(!names.contains(&"d"));
        assert!(!names.contains(&"e"));
    }

    #[test]
    fn test_invalid_json_returns_error() {
        let result = PackageJsonManifest::parse("not json");
        assert!(result.is_err());
    }
}
