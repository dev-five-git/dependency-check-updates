//! Locate string values using borrowed JSON tokens so only the original
//! dependency bytes are replaced. Section and package keys are decoded.

use std::collections::HashMap;
use std::fmt;

use dependency_check_updates_core::patch::{Patch, apply_byte_patches};
use dependency_check_updates_core::{DependencySection, PlannedUpdate};
use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

use crate::parser::DEPENDENCY_SECTIONS;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PatchError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Patches(#[from] dependency_check_updates_core::patch::PatchError),
    #[error("expected exactly one matching entry for {0}")]
    Target(String),
}

// A plain HashMap deserializer would silently accept duplicate keys. A duplicate
// section or dependency makes the location of the intended edit ambiguous.
type Index<'keys, 'de> = HashMap<&'keys str, Option<&'de RawValue>>;

struct Fields<'keys, 'de>(Index<'keys, 'de>);

#[derive(serde::Deserialize)]
struct JsonString<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

impl<'keys, 'de> Visitor<'de> for Fields<'keys, 'de> {
    type Value = Index<'keys, 'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object with unique keys")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        // A sparse plan needs only its own key slots. Unrelated values can
        // be skipped without allocating a string or a map entry.
        while let Some(JsonString(key)) = map.next_key()? {
            let Some(slot) = self.0.get_mut(key.as_ref()) else {
                map.next_value::<IgnoredAny>()?;
                continue;
            };
            if slot.replace(map.next_value()?).is_some() {
                return Err(A::Error::custom("duplicate JSON key"));
            }
        }
        Ok(self.0)
    }
}

fn fields<'keys, 'de>(
    text: &'de str,
    names: impl Iterator<Item = &'keys str>,
) -> Result<Index<'keys, 'de>, serde_json::Error> {
    use serde::Deserializer;
    let wanted = names.map(|key| (key, None)).collect();
    let mut reader = serde_json::Deserializer::from_str(text);
    let fields = (&mut reader).deserialize_map(Fields(wanted))?;
    reader.end()?;
    Ok(fields)
}

#[derive(Debug)]
struct VersionLocation {
    section: DependencySection,
    name: String,
    value_start: usize,
    value_end: usize,
}

// Keep both levels on the same deserializer so nested values share the
// document's recursion limit. Record matches in plan order, but finish parsing
// before reporting a mismatched version so JSON errors still take precedence.
type ExpectedVersions<'a> = HashMap<&'a str, (&'a str, &'a mut bool)>;

enum Verify<'a> {
    Manifest(HashMap<&'a str, ExpectedVersions<'a>>),
    Versions(ExpectedVersions<'a>),
}

impl<'de> DeserializeSeed<'de> for Verify<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Verify<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some(JsonString(key)) = map.next_key()? {
            if let Self::Manifest(sections) = &mut self
                && let Some(versions) = sections.remove(key.as_ref())
            {
                map.next_value_seed(Self::Versions(versions))?;
            } else if let Self::Versions(versions) = &mut self
                && let Some((expected, matched)) = versions.remove(key.as_ref())
            {
                *matched = map.next_value::<JsonString>()?.0 == expected;
            } else {
                // IgnoredAny would accept unpaired surrogates and oversized numbers.
                map.next_value::<serde_json::Value>()?;
            }
        }
        Ok(())
    }
}

pub(crate) struct JsonPatcher;

impl JsonPatcher {
    /// Index the immediate keys of each requested section once. Locations
    /// come back in plan order so applying them needs no second lookup.
    fn scan_for_updates(
        text: &str,
        updates: &[PlannedUpdate],
    ) -> Result<Vec<VersionLocation>, PatchError> {
        let root = fields(text, DEPENDENCY_SECTIONS.iter().map(|(_, key)| *key))?;
        let mut sections = HashMap::new();
        for &(section, key) in DEPENDENCY_SECTIONS {
            if let Some(raw) = root[key]
                && updates.iter().any(|u| u.section == section)
            {
                let names = updates
                    .iter()
                    .filter(|u| u.section == section)
                    .map(|u| u.name.as_str());
                sections.insert(section, fields(raw.get(), names)?);
            }
        }

        let mut locations = Vec::with_capacity(updates.len());
        for update in updates {
            let raw = sections
                .get(&update.section)
                .and_then(|section| section[update.name.as_str()])
                .ok_or_else(|| PatchError::Target(update.name.clone()))?
                .get();
            if serde_json::from_str::<JsonString>(raw)?.0 != update.from {
                return Err(PatchError::Target(update.name.clone()));
            }
            // &RawValue is borrowed directly from text, including both quotes.
            // Use the raw length, even if JSON escapes made the decoded value shorter.
            let start = raw.as_ptr().addr() - text.as_ptr().addr();
            locations.push(VersionLocation {
                section: update.section,
                name: update.name.clone(),
                value_start: start + 1,
                value_end: start + raw.len() - 1,
            });
        }
        Ok(locations)
    }

    #[cfg(test)]
    fn scan_version_locations(text: &str) -> Result<Vec<VersionLocation>, PatchError> {
        let manifest = crate::parser::PackageJsonManifest::parse(text).unwrap();
        let updates: Vec<_> = manifest
            .dependencies
            .into_iter()
            .map(|dep| PlannedUpdate {
                name: dep.name,
                section: dep.section,
                from: dep.current_req,
                to: String::new(),
            })
            .collect();
        Self::scan_for_updates(text, &updates)
    }

    pub(crate) fn apply(text: &str, updates: &[PlannedUpdate]) -> Result<String, PatchError> {
        let locations = Self::scan_for_updates(text, updates)?;
        let patches: Vec<_> = locations
            .iter()
            .zip(updates)
            .map(|(loc, update)| Patch {
                start: loc.value_start,
                end: loc.value_end,
                new_value: update.to.clone(),
            })
            .collect();
        let result = apply_byte_patches(text, &patches)?;
        Self::verify(&result, &locations, updates)?;
        Ok(result)
    }

    fn verify(
        text: &str,
        locations: &[VersionLocation],
        updates: &[PlannedUpdate],
    ) -> Result<(), PatchError> {
        let mut matched = vec![false; updates.len()];
        let mut sections = HashMap::new();
        for ((loc, update), flag) in locations.iter().zip(updates).zip(&mut matched) {
            sections
                .entry(loc.section.label())
                .or_insert_with(HashMap::new)
                .insert(loc.name.as_str(), (update.to.as_str(), flag));
        }
        let mut reader = serde_json::Deserializer::from_str(text);
        Verify::Manifest(sections).deserialize(&mut reader)?;
        reader.end()?;
        if let Some(i) = matched.iter().position(|ok| !ok) {
            return Err(PatchError::Target(locations[i].name.clone()));
        }
        Ok(())
    }

    #[cfg(test)]
    fn apply_patches(text: &str, patches: &[Patch]) -> Result<String, PatchError> {
        let result = apply_byte_patches(text, patches)?;
        serde_json::from_str::<serde::de::IgnoredAny>(&result)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// Build a single-target patch list from the located version positions.
    fn replace_all(locations: &[VersionLocation], new_value: &str) -> Vec<Patch> {
        locations
            .iter()
            .map(|loc| Patch {
                start: loc.value_start,
                end: loc.value_end,
                new_value: new_value.to_owned(),
            })
            .collect()
    }

    /// Build a single-version `PlannedUpdate` in the `Dependencies` section.
    fn update(name: &str, from: &str, to: &str) -> PlannedUpdate {
        PlannedUpdate {
            name: name.to_owned(),
            section: DependencySection::Dependencies,
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    #[test]
    fn test_roundtrip_empty_patches() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let result = JsonPatcher::apply_patches(input, &[]).unwrap();
        assert_eq!(result, input);
    }

    #[test]
    fn test_single_dep_update() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let expected = "{\n  \"dependencies\": {\n    \"react\": \"^18.2.0\"\n  }\n}\n";

        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].name, "react");
        assert_eq!(
            &input[locations[0].value_start..locations[0].value_end],
            "^17.0.0"
        );

        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^18.2.0")).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_multiple_deps_same_section() {
        let input = r#"{
  "dependencies": {
    "react": "^17.0.0",
    "lodash": "^4.17.0"
  }
}
"#;
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 2);

        let patches: Vec<Patch> = locations
            .iter()
            .map(|loc| Patch {
                start: loc.value_start,
                end: loc.value_end,
                new_value: if loc.name == "react" {
                    "^18.2.0".to_owned()
                } else {
                    "^4.17.21".to_owned()
                },
            })
            .collect();

        let result = JsonPatcher::apply_patches(input, &patches).unwrap();
        assert!(result.contains("\"^18.2.0\""));
        assert!(result.contains("\"^4.17.21\""));
        // Verify structure is preserved (indentation, newlines)
        assert!(result.starts_with("{\n  \"dependencies\""));
    }

    #[test]
    fn test_cross_section_update() {
        let input = r#"{
  "dependencies": {
    "react": "^17.0.0"
  },
  "devDependencies": {
    "typescript": "^4.0.0"
  }
}
"#;
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 2);

        let react = locations.iter().find(|l| l.name == "react").unwrap();
        let ts = locations.iter().find(|l| l.name == "typescript").unwrap();

        assert_eq!(react.section, DependencySection::Dependencies);
        assert_eq!(ts.section, DependencySection::DevDependencies);

        let patches = vec![
            Patch {
                start: react.value_start,
                end: react.value_end,
                new_value: "^18.2.0".to_owned(),
            },
            Patch {
                start: ts.value_start,
                end: ts.value_end,
                new_value: "^5.3.0".to_owned(),
            },
        ];

        let result = JsonPatcher::apply_patches(input, &patches).unwrap();
        assert!(result.contains("\"^18.2.0\""));
        assert!(result.contains("\"^5.3.0\""));
    }

    #[test]
    fn test_2space_indent_preserved() {
        // Asserts the byte-diff stays within the value range — distinct from
        // the equality-based indent tests below, so kept as its own test.
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^18.2.0")).unwrap();

        // Verify only the version value changed
        let diff_bytes: Vec<usize> = input
            .bytes()
            .zip(result.bytes())
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .map(|(i, _)| i)
            .collect();

        // Only the major and minor digits change in ^17.0.0 → ^18.2.0.
        assert_eq!(diff_bytes.len(), 2);
        // All changed bytes should be within the patch range
        for &pos in &diff_bytes {
            assert!(pos >= locations[0].value_start && pos < locations[0].value_end);
        }
    }

    #[rstest]
    // Equality-based format-preservation: patching `react: ^17.0.0 → ^18.2.0`
    // must leave every other byte untouched.
    #[case::four_space_indent(
        "{\n    \"dependencies\": {\n        \"react\": \"^17.0.0\"\n    }\n}\n",
        "{\n    \"dependencies\": {\n        \"react\": \"^18.2.0\"\n    }\n}\n"
    )]
    #[case::tab_indent(
        "{\n\t\"dependencies\": {\n\t\t\"react\": \"^17.0.0\"\n\t}\n}\n",
        "{\n\t\"dependencies\": {\n\t\t\"react\": \"^18.2.0\"\n\t}\n}\n"
    )]
    #[case::crlf_line_endings(
        "{\r\n  \"dependencies\": {\r\n    \"react\": \"^17.0.0\"\r\n  }\r\n}\r\n",
        "{\r\n  \"dependencies\": {\r\n    \"react\": \"^18.2.0\"\r\n  }\r\n}\r\n"
    )]
    fn format_preserved_when_patching(#[case] input: &str, #[case] expected: &str) {
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^18.2.0")).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_trailing_newline_preserved() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^18.2.0")).unwrap();
        assert!(result.ends_with('\n'));
    }

    #[test]
    fn test_no_trailing_newline_preserved() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}";
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^18.2.0")).unwrap();
        assert!(result.ends_with('}'));
        assert!(!result.ends_with("}\n"));
    }

    #[test]
    fn test_scoped_package_names() {
        let input = r#"{
  "dependencies": {
    "@types/react": "^18.0.0",
    "@babel/core": "^7.20.0"
  }
}
"#;
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 2);

        let types_react = locations.iter().find(|l| l.name == "@types/react").unwrap();
        assert_eq!(
            &input[types_react.value_start..types_react.value_end],
            "^18.0.0"
        );

        let babel = locations.iter().find(|l| l.name == "@babel/core").unwrap();
        assert_eq!(&input[babel.value_start..babel.value_end], "^7.20.0");
    }

    #[test]
    fn test_range_prefix_preserved() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"~17.0.0\"\n  }\n}\n";

        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "~18.2.0")).unwrap();
        assert!(result.contains("\"~18.2.0\""));
    }

    #[test]
    fn test_scan_locations_correct_positions() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";

        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 1);

        let loc = &locations[0];
        assert_eq!(&input[loc.value_start..loc.value_end], "^17.0.0");
    }

    #[test]
    fn test_validation_catches_corruption() {
        // If we somehow produce invalid JSON, it should error
        let patches = vec![Patch {
            start: 0,
            end: 1,
            new_value: "INVALID".to_owned(),
        }];
        let result = JsonPatcher::apply_patches("{}", &patches);
        assert!(result.is_err());
    }
    #[test]
    fn test_version_with_different_length() {
        // Version string changes length: "^1.0.0" -> "^10.0.0"
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^1.0.0\"\n  }\n}\n";

        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^10.0.0")).unwrap();
        assert!(result.contains("\"^10.0.0\""));
        // Verify it's still valid JSON
        let _: serde_json::Value = serde_json::from_str(&result).unwrap();
    }

    #[test]
    fn test_scan_for_updates_basic() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let updates = vec![update("react", "^17.0.0", "^18.2.0")];
        let locations = JsonPatcher::scan_for_updates(input, &updates).unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].name, "react");
        assert_eq!(
            &input[locations[0].value_start..locations[0].value_end],
            "^17.0.0"
        );
        assert_eq!(
            &input[locations[0].value_start..locations[0].value_end],
            "^17.0.0"
        );
    }

    #[test]
    fn test_scan_for_updates_multiple_sections() {
        let input = r#"{
  "dependencies": {
    "react": "^17.0.0"
  },
  "devDependencies": {
    "typescript": "^4.0.0"
  }
}
"#;
        let updates = vec![
            update("react", "^17.0.0", "^18.2.0"),
            PlannedUpdate {
                name: "typescript".to_owned(),
                section: DependencySection::DevDependencies,
                from: "^4.0.0".to_owned(),
                to: "^5.3.0".to_owned(),
            },
        ];
        let locations = JsonPatcher::scan_for_updates(input, &updates).unwrap();
        assert_eq!(locations.len(), 2);
        let react = locations.iter().find(|l| l.name == "react").unwrap();
        let ts = locations.iter().find(|l| l.name == "typescript").unwrap();
        assert_eq!(react.section, DependencySection::Dependencies);
        assert_eq!(ts.section, DependencySection::DevDependencies);
    }

    #[test]
    fn test_scan_for_updates_only_targets_requested() {
        let input = r#"{
  "dependencies": {
    "react": "^17.0.0",
    "lodash": "^4.17.0"
  }
}
"#;
        // Only update react, not lodash
        let updates = vec![update("react", "^17.0.0", "^18.2.0")];
        let locations = JsonPatcher::scan_for_updates(input, &updates).unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].name, "react");
    }

    #[test]
    fn test_scan_for_updates_apply_roundtrip() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let expected = "{\n  \"dependencies\": {\n    \"react\": \"^18.2.0\"\n  }\n}\n";
        let updates = vec![update("react", "^17.0.0", "^18.2.0")];
        let locations = JsonPatcher::scan_for_updates(input, &updates).unwrap();
        let result =
            JsonPatcher::apply_patches(input, &replace_all(&locations, "^18.2.0")).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_overlapping_patches_error() {
        let input = "{\n  \"dependencies\": {\n    \"react\": \"^17.0.0\"\n  }\n}\n";
        let patches = vec![
            Patch {
                start: 5,
                end: 15,
                new_value: "a".to_owned(),
            },
            Patch {
                start: 10,
                end: 20,
                new_value: "b".to_owned(),
            },
        ];
        let result = JsonPatcher::apply_patches(input, &patches);
        assert!(result.is_err());
    }

    #[rstest]
    // Each case calls `scan_version_locations` and expects a single hit for
    // `react` in the standard `dependencies` section despite JSON features
    // (escaped quotes, nested non-dep braces) that could trip up scanning.
    #[case::escaped_strings_in_other_fields(
        r#"{
  "name": "test \"project\"",
  "dependencies": {
    "react": "^17.0.0"
  }
}
"#
    )]
    #[case::nested_non_dep_section_with_braces(
        r#"{
  "scripts": {
    "build": "echo {test}"
  },
  "dependencies": {
    "react": "^17.0.0"
  }
}
"#
    )]
    #[case::escaped_quotes_in_description(
        r#"{
  "description": "A \"great\" package",
  "dependencies": {
    "react": "^17.0.0"
  }
}
"#
    )]
    fn scan_version_locations_finds_only_react(#[case] input: &str) {
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].name, "react");
    }

    #[test]
    fn test_scan_version_locations_no_dep_sections() {
        let input = r#"{"name": "test", "version": "1.0.0"}"#;
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert!(locations.is_empty());
    }

    #[rstest]
    // Single-section JSON: scan returns one location whose `section` matches.
    #[case::peer_dependencies(
        r#"{
  "peerDependencies": {
    "react": "^17.0.0 || ^18.0.0"
  }
}
"#,
        DependencySection::PeerDependencies
    )]
    #[case::optional_dependencies(
        r#"{
  "optionalDependencies": {
    "fsevents": "^2.3.0"
  }
}
"#,
        DependencySection::OptionalDependencies
    )]
    fn scan_version_locations_section_specific(
        #[case] input: &str,
        #[case] expected_section: DependencySection,
    ) {
        let locations = JsonPatcher::scan_version_locations(input).unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].section, expected_section);
    }

    #[rstest]
    #[case::nested(
        r#"{"config":{"dependencies":{"react":"1.0.0-beta"}},"dependencies":{"react":"1.0.0"}}"#
    )]
    #[case::value_shadow(r#"{"dependencies":{"alias":"react","react":"1.0.0"}}"#)]
    #[case::escaped(r#"{"depend\u0065ncies":{"r\u0065act":"1.0.0"}}"#)]
    #[case::braces(r#"{"msg":"} \"dependencies\": {","dependencies":{"react":"1.0.0"}}"#)]
    fn only_direct_entries_are_updated(#[case] input: &str) {
        let actual = JsonPatcher::apply(input, &[update("react", "1.0.0", "2.0.0")]).unwrap();
        assert_eq!(actual, input.replace("\"1.0.0\"", "\"2.0.0\""));
    }

    #[test]
    fn version_escapes_are_replaced_as_one_complete_token() {
        let input = r#"{"dependencies":{"react":"1.\u0030.0","x":"1.0.0"}}"#;
        let actual = JsonPatcher::apply(input, &[update("react", "1.0.0", "2.0.0")]).unwrap();
        assert_eq!(actual, r#"{"dependencies":{"react":"2.0.0","x":"1.0.0"}}"#);
    }

    #[rstest]
    #[case::missing_section(r#"{"config":{"dependencies":{"react":"1.0.0"}}}"#)]
    #[case::missing_name(r#"{"dependencies":{"nested":{"react":"1.0.0"}}}"#)]
    #[case::wrong_version(r#"{"dependencies":{"react":"1.0.0-beta"}}"#)]
    #[case::duplicate_key(r#"{"dependencies":{"react":"1.0.0","r\u0065act":"1.0.0"}}"#)]
    #[case::duplicate_section(r#"{"dependencies":{},"dependencies":{"react":"1.0.0"}}"#)]
    #[case::invalid_object(r#"{"dependencies":42}"#)]
    fn missing_or_ambiguous_targets_fail(#[case] input: &str) {
        assert!(JsonPatcher::apply(input, &[update("react", "1.0.0", "2.0.0")]).is_err());
    }

    #[test]
    fn validates_the_decoded_value_before_committing() {
        let input = r#"{"dependencies":{"react":"1.0.0"}}"#;
        let result = JsonPatcher::apply(input, &[update("react", "1.0.0", r"2.\u0030.0")]);
        assert!(matches!(result, Err(PatchError::Target(name)) if name == "react"));
    }

    #[test]
    fn verifies_same_package_in_multiple_sections_in_plan_order() {
        let input = r#"{"name":"app","dependencies":{"x":"1","other":"1"},"devDependencies":{"\u0078":"2"},"peerDependencies":{"x":"3"}}"#;
        let updates = [
            PlannedUpdate {
                section: DependencySection::DevDependencies,
                ..update("x", "2", "22")
            },
            update("x", "1", "11"),
        ];
        assert_eq!(
            JsonPatcher::apply(input, &updates).unwrap(),
            r#"{"name":"app","dependencies":{"x":"11","other":"1"},"devDependencies":{"\u0078":"22"},"peerDependencies":{"x":"3"}}"#
        );
    }

    #[test]
    fn verification_requires_the_expected_section_and_key() {
        let updates = [update("react", "1", "2")];
        let locations =
            JsonPatcher::scan_for_updates(r#"{"dependencies":{"react":"1"}}"#, &updates).unwrap();
        let verify = |text: &str| JsonPatcher::verify(text, &locations, &updates);
        assert!(matches!(
            verify(r#"{"dependencies":[]}"#),
            Err(PatchError::Json(_))
        ));
        for missing in ["{}", r#"{"dependencies":{"other":"2"}}"#] {
            assert!(matches!(verify(missing), Err(PatchError::Target(name)) if name == "react"));
        }
    }

    #[test]
    fn target_errors_follow_plan_order_after_validating_all_json() {
        let updates = [
            update("second", "1", r"2.\u0030"),
            update("first", "1", r"3.\u0030"),
        ];
        let input = r#"{"dependencies":{"first":"1","second":"1"}}"#;
        let result = JsonPatcher::apply(input, &updates);
        assert!(matches!(result, Err(PatchError::Target(name)) if name == "second"));
        let invalid = r#"{"dependencies":{"first":"1","second":"1"},"extra":1e9999}"#;
        assert!(matches!(
            JsonPatcher::apply(invalid, &updates),
            Err(PatchError::Json(_))
        ));
    }

    #[rstest]
    #[case(r#"{"bad":1e9999,"dependencies":{"react":"1"}}"#)]
    #[case(r#"{"dependencies":{"react":"1","bad":1e9999}}"#)]
    #[case(r#"{"dependencies":{"react":"1"},"bad":"\uD800"}"#)]
    #[case(r#"{"dependencies":{"react":"1"},"devDependencies":{"other":"\uD800"}}"#)]
    #[case(r#"{"dependencies":{"react":"1"}} []"#)]
    fn invalid_unrelated_values_are_still_json_errors(#[case] input: &str) {
        let result = JsonPatcher::apply(input, &[update("react", "1", "2")]);
        assert!(matches!(result, Err(PatchError::Json(_))));
    }

    #[test]
    fn dependency_values_share_the_document_recursion_budget() {
        for depth in 124..=128 {
            let input = format!(
                r#"{{"dependencies":{{"extra":{}0{},"react":"1"}}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            );
            let result = JsonPatcher::apply(&input, &[update("react", "1", "2")]);
            match serde_json::from_str::<serde_json::Value>(&input) {
                Ok(_) => assert_eq!(result.unwrap(), input.replace("\"1\"", "\"2\"")),
                Err(_) => assert!(matches!(result, Err(PatchError::Json(_)))),
            }
        }
    }
}
