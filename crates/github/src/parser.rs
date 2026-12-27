//! Action references are matched by YAML path and patched in the original bytes.

use dependency_check_updates_core::{DependencySection, DependencySpec, is_version_ref};
use dependency_check_updates_docker::YamlPins;

/// A located `uses:` directive in the workflow text.
#[derive(Debug)]
pub struct UsesLocation {
    /// `owner/repo` or `owner/repo/sub/path` — preserved verbatim from the
    /// source so output matches what the user wrote.
    pub name: String,
    /// The version ref as it appears after `@` (without surrounding quotes).
    pub current_ref: String,
    /// Absolute byte offset (inclusive) of the first character of the ref.
    pub ref_start: usize,
    /// Absolute byte offset (exclusive) of one past the last character of
    /// the ref. The range `[ref_start, ref_end)` covers exactly the ref bytes,
    /// excluding any surrounding quotes or trailing whitespace/comments.
    pub ref_end: usize,
}

/// Parsed workflow manifest.
#[derive(Debug)]
pub struct WorkflowManifest {
    /// Version-like `uses:` refs collected as dependency specs.
    pub dependencies: Vec<DependencySpec>,
}

impl WorkflowManifest {
    /// Locate action and container references with one walk of the YAML tree.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut pins = YamlPins::parse(text)?;
        let mut dependencies: Vec<_> = std::mem::take(&mut pins.actions)
            .into_iter()
            .filter_map(locate)
            .map(|loc| DependencySpec {
                name: loc.name,
                current_req: loc.current_ref,
                section: DependencySection::GitHubActions,
                path_version: None,
            })
            .collect();
        dependencies.extend(pins.into_image_dependencies());
        Ok(Self { dependencies })
    }
}

pub fn scan(text: &str) -> Vec<UsesLocation> {
    YamlPins::parse(text)
        .unwrap_or_default()
        .actions
        .into_iter()
        .filter_map(locate)
        .collect()
}

fn locate((inner, start): (&str, usize)) -> Option<UsesLocation> {
    let (name, git_ref) = inner.split_once('@')?;
    if !name.contains('/') || !is_version_ref(git_ref) {
        return None;
    }
    Some(UsesLocation {
        name: name.to_owned(),
        current_ref: git_ref.to_owned(),
        ref_start: start + name.len() + 1,
        ref_end: start + inner.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    // Yaml that produces EXACTLY one `uses:` match — name, ref, and byte
    // offsets must slice back to the recorded ref.
    #[case::basic_multiline_indent(
        "jobs:\n  test:\n    steps:\n      - uses: actions/checkout@v5\n",
        "actions/checkout",
        "v5"
    )]
    #[case::trailing_comment(
        "      - uses: actions/checkout@v5  # pinned\n",
        "actions/checkout",
        "v5"
    )]
    #[case::single_quoted("      - uses: 'actions/checkout@v5'\n", "actions/checkout", "v5")]
    #[case::double_quoted("      - uses: \"actions/checkout@v5\"\n", "actions/checkout", "v5")]
    #[case::no_leading_dash("      uses: actions/checkout@v5\n", "actions/checkout", "v5")]
    #[case::subdir_action(
        "      - uses: actions/checkout/sub/path@v5\n",
        "actions/checkout/sub/path",
        "v5"
    )]
    #[case::crlf_line_ending("      - uses: actions/checkout@v5\r\n", "actions/checkout", "v5")]
    #[case::bare_semver_no_v_prefix(
        "      - uses: actions/checkout@1.2.3\n",
        "actions/checkout",
        "1.2.3"
    )]
    #[case::bare_semver_major_only("      - uses: actions/checkout@5\n", "actions/checkout", "5")]
    #[case::calendar_version_supported(
        "      - uses: cal/ver@2024.01.01\n",
        "cal/ver",
        "2024.01.01"
    )]
    fn scan_yields_single_match(
        #[case] yaml: &str,
        #[case] expected_name: &str,
        #[case] expected_ref: &str,
    ) {
        let locs = scan(yaml);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].name, expected_name);
        assert_eq!(locs[0].current_ref, expected_ref);
        // Offsets must slice the original text back to the recorded ref,
        // with no `\r`/quote/comment bleed.
        assert_eq!(&yaml[locs[0].ref_start..locs[0].ref_end], expected_ref);
    }

    #[rstest]
    // Yaml the scanner intentionally rejects (no `uses:` match emitted).
    #[case::skips_branch_ref("      - uses: foo/bar@main\n")]
    #[case::skips_sha_ref("      - uses: foo/bar@8e5e7e5a3b4c1234abcdef0123456789abcdef01\n")]
    // The literal text "uses:" appears in a scalar value, not as a key.
    #[case::ignores_uses_as_value("      description: This uses: pattern is fine\n")]
    #[case::ignores_missing_slash("      - uses: checkout@v5\n")]
    #[case::empty_value_skipped("      - uses:\n")]
    fn scan_yields_no_matches(#[case] yaml: &str) {
        let locs = scan(yaml);
        assert!(locs.is_empty(), "expected no matches, got {locs:?}");
    }

    #[test]
    fn scan_ignores_uses_inside_comment_but_finds_real_one() {
        let yaml = "      # uses: foo/bar@v1\n      - uses: actions/checkout@v5\n";
        let locs = scan(yaml);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].name, "actions/checkout");
    }

    #[test]
    fn workflow_paths_ignore_script_examples_and_inputs_and_keep_byte_offsets() {
        let text = "name: 알림🦀\r\njobs:\r\n  build:\r\n    steps:\r\n      - run: |\r\n          - uses: example/fake@v1\r\n      - \"uses\": 'org/real@v2'\r\n        with:\r\n          uses: also/fake@v2\r\n      - { uses: org/real@v3 }\r\n  reusable:\r\n    uses: org/repo/.github/workflows/a.yml@v4\r\n";
        let refs: Vec<_> = scan(text)
            .into_iter()
            .map(|p| &text[p.ref_start..p.ref_end])
            .collect();
        assert_eq!(refs, ["v2", "v3", "v4"]);
        let action = "runs:\n  using: composite\n  steps:\n    - uses: org/real@v2\n";
        assert_eq!(scan(action).len(), 1);
        assert!(WorkflowManifest::parse("jobs: [invalid").is_err());
    }

    #[test]
    fn scan_multiple_lines() {
        let yaml = concat!(
            "jobs:\n  test:\n    steps:\n",
            "      - uses: actions/checkout@v4\n",
            "      - uses: actions/setup-node@v3\n",
            "      - uses: changepacks/action@main\n",
        );
        let locs = scan(yaml);
        assert_eq!(locs.len(), 2);
        assert_eq!(locs[0].name, "actions/checkout");
        assert_eq!(locs[1].name, "actions/setup-node");
    }

    #[test]
    fn scan_offsets_match_original_text() {
        // Smoke test: every recorded location must slice the original text
        // back into the recorded `current_ref`.
        let yaml = concat!(
            "jobs:\n  a:\n    steps:\n",
            "      - uses: actions/checkout@v4\n",
            "      - uses: 'actions/setup-node@v3'\n",
            "      - uses: \"oven-sh/setup-bun@v2\"  # comment\n",
        );
        let locs = scan(yaml);
        assert_eq!(locs.len(), 3);
        for loc in &locs {
            assert_eq!(&yaml[loc.ref_start..loc.ref_end], loc.current_ref);
        }
    }

    #[test]
    fn parse_workflow_manifest_collects_dependency_spec() {
        let yaml = "      - uses: actions/checkout@v5\n";
        let m = WorkflowManifest::parse(yaml).unwrap();
        assert_eq!(m.dependencies.len(), 1);
        assert_eq!(m.dependencies[0].name, "actions/checkout");
        assert_eq!(m.dependencies[0].current_req, "v5");
    }
}
