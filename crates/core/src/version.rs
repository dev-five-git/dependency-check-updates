//! Generic, ecosystem-agnostic version selection.
//!
//! npm, crates.io, and the GitHub Tags API all pick a target version from a
//! sorted candidate list using the same algorithm — only the concrete version
//! type and the fallback values differ. This module captures that algorithm
//! once behind the [`SelectableVersion`] trait so the three registry clients
//! no longer carry near-identical copies of it.

use std::str::FromStr;

use crate::DcuError;
use crate::types::{DependencySpec, ResolvedVersion, TargetLevel};
use crate::util::strip_range_prefix;

/// A version type the [`select_version`] algorithm can operate on.
///
/// Implemented in this crate for both `node_semver::Version` and
/// `semver::Version`. The impls live here (rather than in the ecosystem
/// crates) because both the Node and GitHub registries resolve
/// `node_semver::Version`; a per-crate impl would violate the orphan rule.
pub trait SelectableVersion: std::fmt::Display {
    /// Whether this version carries a pre-release tag (e.g. `-rc.1`).
    fn is_prerelease(&self) -> bool;
    /// Major version component.
    fn major(&self) -> u64;
    /// Minor version component.
    fn minor(&self) -> u64;
    /// Patch version component.
    fn patch(&self) -> u64;
}

impl SelectableVersion for node_semver::Version {
    fn is_prerelease(&self) -> bool {
        !self.pre_release.is_empty()
    }
    fn major(&self) -> u64 {
        self.major
    }
    fn minor(&self) -> u64 {
        self.minor
    }
    fn patch(&self) -> u64 {
        self.patch
    }
}

impl SelectableVersion for semver::Version {
    fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
    fn major(&self) -> u64 {
        self.major
    }
    fn minor(&self) -> u64 {
        self.minor
    }
    fn patch(&self) -> u64 {
        self.patch
    }
}

impl SelectableVersion for pep440_rs::Version {
    /// `any_prerelease` covers alpha/beta/rc *and* dev releases — all of which
    /// are "not a final stable release" for selection purposes.
    fn is_prerelease(&self) -> bool {
        self.any_prerelease()
    }
    fn major(&self) -> u64 {
        self.release().first().copied().unwrap_or(0)
    }
    fn minor(&self) -> u64 {
        self.release().get(1).copied().unwrap_or(0)
    }
    fn patch(&self) -> u64 {
        self.release().get(2).copied().unwrap_or(0)
    }
}

/// Return the highest stable version from an ascending sorted version slice.
///
/// Registry clients use this for their shared "latest stable" fallback after
/// filtering and sorting concrete ecosystem versions. Pre-release versions are
/// skipped; returns `None` when the list is empty or contains only
/// pre-releases.
#[must_use]
pub fn highest_stable<V: SelectableVersion>(sorted_asc: &[V]) -> Option<String> {
    sorted_asc
        .iter()
        .rev()
        .find(|v| !v.is_prerelease())
        .map(ToString::to_string)
}

/// Select the best candidate for `target` from a pre-sorted (ascending)
/// `all_versions` list.
///
/// `current` is the user's currently-pinned version (already parsed), used for
/// the "prerelease tail" policy and to constrain `Minor`/`Patch` to the same
/// major(.minor).
///
/// Two fallbacks are split out so the registries can share one implementation
/// despite differing edge-case behaviour:
/// - `latest_for_stable` is returned for `Latest` when `current` is stable,
///   and for an empty candidate list. npm/crates.io pass the registry's latest
///   stable; GitHub passes its highest stable tag.
/// - `unparseable_minor_patch` is returned for `Minor`/`Patch` when `current`
///   could not be parsed. npm/crates.io fall back to the latest stable here;
///   GitHub passes `None` (an unparseable ref gives no major to stay on).
#[must_use]
pub fn select_version<V: SelectableVersion>(
    current: Option<&V>,
    all_versions: &[V],
    target: TargetLevel,
    latest_for_stable: Option<&str>,
    unparseable_minor_patch: Option<&str>,
) -> Option<String> {
    if all_versions.is_empty() {
        return latest_for_stable.map(ToOwned::to_owned);
    }

    let current_is_prerelease = current.is_some_and(SelectableVersion::is_prerelease);

    // Accept any stable version; accept a pre-release only when the user is
    // already on a pre-release of the *same* major.minor.patch train. Written
    // without `unwrap`/`expect` so the function carries no panic path.
    let accept = |v: &&V| -> bool {
        if !v.is_prerelease() {
            return true;
        }
        current.is_some_and(|cur| {
            cur.is_prerelease()
                && v.major() == cur.major()
                && v.minor() == cur.minor()
                && v.patch() == cur.patch()
        })
    };

    // `match` is kept (for variant-exhaustiveness) but every arm body is an
    // expression that begins on the arm line, so each branch is a single
    // covered region.
    match target {
        TargetLevel::Latest if current_is_prerelease => all_versions
            .iter()
            .rev()
            .find(accept)
            .map(ToString::to_string),
        TargetLevel::Latest => latest_for_stable.map(ToOwned::to_owned),
        TargetLevel::Greatest | TargetLevel::Newest => all_versions.last().map(ToString::to_string),
        TargetLevel::Minor => match current {
            None => unparseable_minor_patch.map(ToOwned::to_owned),
            Some(cur) => all_versions
                .iter()
                .rev()
                .find(|v| v.major() == cur.major() && accept(v))
                .map(ToString::to_string),
        },
        TargetLevel::Patch => match current {
            None => unparseable_minor_patch.map(ToOwned::to_owned),
            Some(cur) => all_versions
                .iter()
                .rev()
                .find(|v| v.major() == cur.major() && v.minor() == cur.minor() && accept(v))
                .map(ToString::to_string),
        },
    }
}

/// Strip the range prefix from `current_req_str`, parse the remainder as `V`,
/// and run [`select_version`] with the parsed current and `latest` filling
/// BOTH the `latest_for_stable` and `unparseable_minor_patch` fallback slots.
///
/// The three per-language registries (`npm`, `crates.io`, `PyPI`) share this
/// exact strip→parse→select sequence and the same identical-fallback policy
/// (each ecosystem's `latest` field doubles as both fallbacks). Centralising
/// it here matches the existing centralisation of [`select_version`] itself
/// and removes a parallel block of code that had been reimplemented in each
/// registry crate.
///
/// `latest` is `Option<&str>` (not `Option<&String>`) so callers can pass
/// either an owned `Option<String>` (`x.as_deref()`) or a borrow without
/// further allocation. Returns `None` when no candidate matches.
#[must_use]
pub fn parse_and_select<V>(
    current_req_str: &str,
    all_versions: &[V],
    target: TargetLevel,
    latest: Option<&str>,
) -> Option<String>
where
    V: SelectableVersion + FromStr,
{
    let stripped = strip_range_prefix(current_req_str);
    let current = V::from_str(stripped).ok();
    select_version(current.as_ref(), all_versions, target, latest, latest)
}

/// Return `true` when the current requirement string resolves to a pre-release
/// version after stripping any leading range operator.
///
/// Strips the range prefix with [`strip_range_prefix`], parses the remainder
/// as `V`, and delegates to [`SelectableVersion::is_prerelease`]. Returns
/// `false` for any input that cannot be parsed (e.g. `"*"` or `""`), matching
/// the convention that an unparseable requirement is treated as stable.
///
/// Used by registry fast-paths that need to know whether the user's current
/// pin is a pre-release before deciding whether to skip the full version-list
/// enumeration.
#[must_use]
pub fn current_req_is_prerelease<V>(current_req: &str) -> bool
where
    V: SelectableVersion + FromStr,
{
    V::from_str(strip_range_prefix(current_req)).is_ok_and(|v| v.is_prerelease())
}

/// Metadata prepared for a single package and target, discarded after selection.
pub enum PackageVersions<V> {
    /// The answer is independent of the pin (e.g. publish date or local path).
    Fixed(ResolvedVersion),
    /// Ascending candidates and the registry's stable fallback.
    Sorted {
        /// Latest stable version reported by the registry.
        latest: Option<String>,
        /// Valid, available releases, including prereleases.
        versions: Vec<V>,
    },
}

impl<V: SelectableVersion + FromStr> PackageVersions<V> {
    /// Apply this declaration's requirement to the prepared version list.
    #[must_use]
    pub fn select(&self, dep: &DependencySpec, target: TargetLevel) -> ResolvedVersion {
        let answer = match self {
            Self::Fixed(answer) => answer.clone(),
            Self::Sorted { latest, versions } => ResolvedVersion {
                latest: latest.clone(),
                selected: parse_and_select(&dep.current_req, versions, target, latest.as_deref()),
            },
        };
        tracing::debug!(package = %dep.name, current = %dep.current_req, %target, selected = ?answer.selected, "resolved version");
        answer
    }
}

/// Prepare each package once within one registry/target batch. The loader can
/// skip enumerating versions for `latest` only if *all* its pins are stable.
/// Select before returning from each future so even a large batch never needs
/// to retain all the parsed responses at once.
pub async fn resolve_packages<'a, K, V, Fut>(
    registry: &'static str,
    deps: impl IntoIterator<Item = &'a DependencySpec>,
    target: TargetLevel,
    key: impl Fn(&'a DependencySpec) -> K,
    prepare: impl Fn(&'a DependencySpec, bool) -> Fut,
) -> Vec<(usize, Result<ResolvedVersion, DcuError>)>
where
    K: Eq + std::hash::Hash,
    V: SelectableVersion + FromStr,
    Fut: Future<Output = Result<PackageVersions<V>, DcuError>>,
{
    let mut groups = std::collections::HashMap::new();
    let mut declarations = 0;
    for (index, dep) in deps.into_iter().enumerate() {
        declarations += 1;
        groups
            .entry(key(dep))
            .or_insert_with(Vec::new)
            .push((index, dep));
    }
    if !groups.is_empty() {
        tracing::info!(registry, declarations, groups = groups.len(), %target, "resolving package groups");
    }
    let batches = futures_util::future::join_all(groups.into_values().map(|group| {
        let stable_latest = target == TargetLevel::Latest
            && !group
                .iter()
                .any(|(_, dep)| current_req_is_prerelease::<V>(&dep.current_req));
        let request = prepare(group[0].1, stable_latest);
        async move {
            let package = request.await.map_err(|error| match error {
                DcuError::RegistryLookup { detail, .. } => detail,
                other => other.to_string(),
            });
            let mut results = Vec::with_capacity(group.len());
            for (index, dep) in group {
                let result = package
                    .as_ref()
                    .map(|package| package.select(dep, target))
                    .map_err(|detail| DcuError::RegistryLookup {
                        package: dep.name.clone(),
                        detail: detail.clone(),
                    });
                results.push((index, result));
            }
            results
        }
    }))
    .await;
    let mut results: Vec<_> = batches.into_iter().flatten().collect();
    results.sort_unstable_by_key(|(index, _)| *index);
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn vers(specs: &[&str]) -> Vec<semver::Version> {
        let mut v: Vec<_> = specs
            .iter()
            .filter_map(|s| semver::Version::parse(s).ok())
            .collect();
        v.sort();
        v
    }

    fn parse(s: &str) -> Option<semver::Version> {
        semver::Version::parse(s).ok()
    }

    #[tokio::test]
    async fn shared_loader_errors_keep_each_declaration_name_and_cause() {
        let deps = ["Example_Pkg", "example-pkg"].map(|name| DependencySpec {
            name: name.into(),
            current_req: "1.0.0".into(),
            section: crate::DependencySection::Dependencies,
            path_version: None,
        });
        let cause = || DcuError::NoManifest {
            path: "missing".into(),
        };
        let expected_detail = cause().to_string();
        let results = resolve_packages::<_, semver::Version, _>(
            "test",
            &deps,
            TargetLevel::Latest,
            |_| "example-pkg",
            |_, _| std::future::ready(Err(cause())),
        )
        .await;

        assert_eq!(results.len(), deps.len());
        for (index, result) in results {
            let Err(DcuError::RegistryLookup { package, detail }) = result else {
                panic!("expected a registry error for declaration {index}");
            };
            assert_eq!(package, deps[index].name);
            assert_eq!(detail, expected_detail);
        }
    }

    #[tokio::test]
    async fn prepares_once_per_group_even_when_pins_and_sections_differ() {
        use crate::DependencySection::{Dependencies, DevDependencies};
        let deps = [
            ("first", "^1.0.0", Dependencies),
            ("second", "~1.0.0", Dependencies),
            ("first", "2.0.0-rc.1", DevDependencies),
        ]
        .map(|(name, req, section)| DependencySpec {
            name: name.into(),
            current_req: req.into(),
            section,
            path_version: None,
        });
        let prepares = std::cell::Cell::new(0);
        let results = resolve_packages(
            "test",
            &deps,
            TargetLevel::Latest,
            |dep| &dep.name,
            |dep, stable_latest| {
                prepares.set(prepares.get() + 1);
                assert_eq!(stable_latest, dep.name == "second");
                std::future::ready(Ok(PackageVersions::Sorted {
                    latest: Some("1.0.1".into()),
                    versions: vers(&["1.0.1", "2.0.0-rc.2"]),
                }))
            },
        )
        .await;
        assert_eq!(prepares.get(), 2);
        let selected: Vec<_> = results
            .into_iter()
            .map(|(i, r)| (i, r.unwrap().selected.unwrap()))
            .collect();
        assert_eq!(
            selected,
            [
                (0, "1.0.1".to_owned()),
                (1, "1.0.1".to_owned()),
                (2, "2.0.0-rc.2".to_owned())
            ]
        );
    }

    /// Whole-algorithm coverage for [`select_version`] against
    /// `semver::Version`. Every case captures the unique combination of
    /// `(current, candidates, target, latest_for_stable, unparseable_minor_patch)`
    /// → expected output that the three registry clients depend on.
    ///
    /// `current_str = None` simulates an unparseable current pin; the
    /// `unparseable_*` case proves the dedicated fallback wins over
    /// `latest_for_stable` for `Minor`/`Patch`.
    #[rstest]
    #[case::empty_returns_latest_for_stable(
        None,
        &[],
        TargetLevel::Greatest,
        Some("1.0.0"),
        None,
        Some("1.0.0"),
    )]
    #[case::latest_stable_returns_fallback(
        Some("1.0.0"),
        &["1.0.0", "1.5.0", "2.0.0"],
        TargetLevel::Latest,
        Some("2.0.0"),
        None,
        Some("2.0.0"),
    )]
    #[case::minor_stays_on_major(
        Some("1.0.0"),
        &["1.0.0", "1.5.0", "2.0.0"],
        TargetLevel::Minor,
        None,
        None,
        Some("1.5.0"),
    )]
    #[case::patch_stays_on_minor(
        Some("1.0.0"),
        &["1.0.0", "1.0.5", "1.1.0", "2.0.0"],
        TargetLevel::Patch,
        None,
        None,
        Some("1.0.5"),
    )]
    #[case::greatest_includes_prerelease(
        Some("1.0.0"),
        &["1.0.0", "2.0.0-rc.1"],
        TargetLevel::Greatest,
        None,
        None,
        Some("2.0.0-rc.1"),
    )]
    // Stable current + Latest → returns latest_for_stable, never a prerelease.
    #[case::latest_stable_excludes_prerelease_via_fallback(
        Some("1.0.0"),
        &["1.0.0", "2.0.0-rc.1"],
        TargetLevel::Latest,
        Some("1.0.0"),
        None,
        Some("1.0.0"),
    )]
    // Current on 2.0.0-rc.1 → Latest may climb the same train.
    #[case::prerelease_tail_same_train(
        Some("2.0.0-rc.1"),
        &["1.1.0", "2.0.0-rc.1", "2.0.0-rc.2"],
        TargetLevel::Latest,
        Some("1.1.0"),
        None,
        Some("2.0.0-rc.2"),
    )]
    // current None (unparseable) → returns the unparseable fallback, not latest_for_stable.
    #[case::unparseable_minor_uses_dedicated_fallback(
        None,
        &["1.0.0", "2.0.0"],
        TargetLevel::Minor,
        Some("2.0.0"),
        None,
        None,
    )]
    // Patch with current None (unparseable) → returns the unparseable fallback.
    // Exercises the early-return arm in `TargetLevel::Patch` (line 142).
    #[case::unparseable_patch_uses_dedicated_fallback(
        None,
        &["1.0.0", "1.0.1", "2.0.0"],
        TargetLevel::Patch,
        Some("2.0.0"),
        None,
        None,
    )]
    // `Newest` is the second arm under `Greatest | Newest` (line 127); proves
    // it picks the last entry just like `Greatest`.
    #[case::newest_returns_last_candidate(
        Some("1.0.0"),
        &["1.0.0", "1.5.0", "2.0.0"],
        TargetLevel::Newest,
        None,
        None,
        Some("2.0.0"),
    )]
    fn select_version_cases(
        #[case] current_str: Option<&str>,
        #[case] version_strs: &[&str],
        #[case] target: TargetLevel,
        #[case] latest_for_stable: Option<&str>,
        #[case] unparseable_minor_patch: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let cur = current_str.and_then(parse);
        let candidates = vers(version_strs);
        let selected = select_version(
            cur.as_ref(),
            &candidates,
            target,
            latest_for_stable,
            unparseable_minor_patch,
        );
        assert_eq!(selected, expected.map(ToOwned::to_owned));
    }

    #[rstest]
    #[case::empty(&[], None)]
    #[case::stable_prerelease_mix(
        &["1.0.0", "2.0.0-alpha.1", "2.0.0", "3.0.0-rc.1"],
        Some("2.0.0"),
    )]
    #[case::all_prerelease(&["1.0.0-alpha.1", "2.0.0-rc.1"], None)]
    fn highest_stable_cases(#[case] version_strs: &[&str], #[case] expected: Option<&str>) {
        let candidates = vers(version_strs);

        let selected = highest_stable(&candidates);

        assert_eq!(selected.as_deref(), expected);
    }

    /// Coverage for [`current_req_is_prerelease`] against both `semver::Version`
    /// (node/GitHub semantics: `!pre_release.is_empty()`) and `pep440_rs::Version`
    /// (`PyPI` semantics: `any_prerelease()`). Unparseable inputs must return `false`.
    #[rstest]
    // semver::Version — stable inputs
    #[case::semver_stable_bare("1.2.3", false)]
    #[case::semver_stable_caret("^1.2.3", false)]
    #[case::semver_stable_tilde("~2.0.0", false)]
    #[case::semver_stable_gte(">=3.0.0", false)]
    // semver::Version — prerelease inputs
    #[case::semver_prerelease_bare("1.0.0-rc.1", true)]
    #[case::semver_prerelease_caret("^2.0.0-beta.3", true)]
    // semver::Version — unparseable (star, empty) → false
    #[case::semver_unparseable_star("*", false)]
    #[case::semver_unparseable_empty("", false)]
    fn current_req_is_prerelease_semver_cases(#[case] input: &str, #[case] expected: bool) {
        assert_eq!(
            current_req_is_prerelease::<semver::Version>(input),
            expected
        );
    }

    #[rstest]
    // pep440_rs::Version — stable inputs
    #[case::pep440_stable_bare("1.2.3", false)]
    #[case::pep440_stable_gte(">=2.0.0", false)]
    // pep440_rs::Version — prerelease inputs (alpha, beta, rc, dev)
    #[case::pep440_alpha("2.0.0a1", true)]
    #[case::pep440_beta("1.0.0b2", true)]
    #[case::pep440_rc("3.0.0rc1", true)]
    #[case::pep440_dev("1.0.dev0", true)]
    #[case::pep440_rc_with_prefix(">=2.0.0rc1", true)]
    // pep440_rs::Version — unparseable → false
    #[case::pep440_unparseable_star("*", false)]
    #[case::pep440_unparseable_empty("", false)]
    fn current_req_is_prerelease_pep440_cases(#[case] input: &str, #[case] expected: bool) {
        assert_eq!(
            current_req_is_prerelease::<pep440_rs::Version>(input),
            expected
        );
    }

    #[test]
    fn test_selectable_version_trait_accessors() {
        let v = semver::Version::parse("3.4.5-beta.1").unwrap();
        assert!(v.is_prerelease());
        assert_eq!(v.major(), 3);
        assert_eq!(v.minor(), 4);
        assert_eq!(v.patch(), 5);

        let nv = node_semver::Version::parse("6.7.8").unwrap();
        assert!(!nv.is_prerelease());
        assert_eq!(nv.major(), 6);
        assert_eq!(nv.minor(), 7);
        assert_eq!(nv.patch(), 8);

        let pv: pep440_rs::Version = "9.10.11".parse().unwrap();
        assert!(!pv.is_prerelease());
        assert_eq!(pv.major(), 9);
        assert_eq!(pv.minor(), 10);
        assert_eq!(pv.patch(), 11);

        // PEP 440 pre/dev releases and short release tuples.
        let pre: pep440_rs::Version = "2.0a1".parse().unwrap();
        assert!(pre.is_prerelease());
        assert_eq!(pre.major(), 2);
        assert_eq!(pre.minor(), 0);
        let dev: pep440_rs::Version = "1.0.dev0".parse().unwrap();
        assert!(dev.is_prerelease());
        let short: pep440_rs::Version = "5".parse().unwrap();
        assert_eq!(short.major(), 5);
        assert_eq!(short.minor(), 0);
        assert_eq!(short.patch(), 0);
    }
}
