//! npm workspaces can link a sibling through an ordinary semver requirement.
//! Keep such edges local without treating every same-named package as local.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use dependency_check_updates_core::{DcuError, DependencySpec, ManifestKind, Scanner};
use globset::{GlobBuilder, GlobMatcher};
use node_semver::{Range, Version};
use serde_json::Value;

struct Workspace {
    root: PathBuf,
    patterns: Vec<(GlobMatcher, bool)>,
    versions: HashMap<String, Vec<Version>>,
}

impl Workspace {
    fn collect_versions<'a>(
        &mut self,
        candidates: &[PathBuf],
        selected: &HashMap<&Path, &str>,
        identity: &impl Fn(&Path) -> Option<(&'a str, &'a str)>,
    ) -> Result<(), DcuError> {
        for path in candidates {
            if self.contains(path) {
                if let Some((name, ver)) = identity(path) {
                    self.add_version(name, ver);
                } else {
                    let json = parse(path, &read(path, selected)?)?;
                    if let (Some(name), Some(ver)) =
                        (json["name"].as_str(), json["version"].as_str())
                    {
                        self.add_version(name, ver);
                    }
                }
            }
        }
        Ok(())
    }

    fn add_version(&mut self, name: &str, ver: &str) {
        if let Ok(version) = Version::parse(ver) {
            self.versions
                .entry(name.to_owned())
                .or_default()
                .push(version);
        }
    }

    fn contains(&self, path: &Path) -> bool {
        path.strip_prefix(&self.root)
            .ok()
            .and_then(Path::parent)
            .is_some_and(|relative| {
                self.patterns
                    .iter()
                    .rev()
                    .find(|(glob, _)| glob.is_match(relative))
                    .is_some_and(|(_, include)| *include)
            })
    }
}

/// Local npm packages available to the manifests selected for this invocation.
#[derive(Default)]
pub struct NpmWorkspaces(Vec<Workspace>);

fn read<'a>(path: &Path, selected: &HashMap<&Path, &'a str>) -> Result<Cow<'a, str>, DcuError> {
    if let Some(text) = selected.get(path) {
        return Ok(Cow::Borrowed(text));
    }
    std::fs::read_to_string(path)
        .map(Cow::Owned)
        .map_err(|source| DcuError::Io {
            path: path.to_owned(),
            source,
        })
}

fn parse(path: &Path, text: &str) -> Result<Value, DcuError> {
    serde_json::from_str(text).map_err(|e| DcuError::ManifestParse {
        path: path.to_owned(),
        detail: e.to_string(),
    })
}

// A command run from a workspace member can still resolve its siblings.
// Stop at the checkout (including a worktree's .git file) or installation.
fn ancestor_manifests(root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    root.ancestors()
        .take_while(|dir| !dir.ends_with("node_modules") && !dir.join(".git").exists())
        .filter_map(Path::parent)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("package.json"))
        .filter(|path| path.is_file() && !path.is_symlink())
}

impl NpmWorkspaces {
    /// Reuse deep discovery and existing manifest snapshots. A shallow or
    /// targeted run may need sibling names and versions for context only.
    ///
    /// # Errors
    /// Returns errors reading member manifests or parsing workspace patterns.
    pub fn discover<'a>(
        root: &Path,
        manifests: impl IntoIterator<Item = (&'a Path, &'a str)>,
        complete: bool,
    ) -> Result<Self, DcuError> {
        Self::discover_with_identities(root, manifests, complete, |_| None)
    }

    /// Reuse names and versions from the same validated manifest snapshots.
    /// For uncached members, read and validate the complete manifest as usual.
    ///
    /// # Errors
    /// Returns errors reading member manifests or parsing workspace patterns.
    pub fn discover_with_identities<'a>(
        root: &Path,
        manifests: impl IntoIterator<Item = (&'a Path, &'a str)>,
        complete: bool,
        identity: impl Fn(&Path) -> Option<(&'a str, &'a str)>,
    ) -> Result<Self, DcuError> {
        let selected: HashMap<_, _> = manifests.into_iter().collect();
        if selected.is_empty() {
            return Ok(Self::default());
        }
        let mut roots: BTreeSet<_> = selected.keys().map(|p| p.to_path_buf()).collect();
        if !complete {
            for path in selected.keys() {
                for dir in path.ancestors().skip(2).take_while(|p| p.starts_with(root)) {
                    let ancestor = dir.join("package.json");
                    if ancestor.is_file() {
                        roots.insert(ancestor);
                    }
                }
            }
        }
        let mut workspaces = Vec::new();
        let mut scopes = Vec::new();
        let mut scan_root = root.to_owned();
        for path in roots.into_iter().chain(ancestor_manifests(root)) {
            let text = read(&path, &selected)?;
            if !text.contains("workspaces") && !text.contains("\\u") {
                continue;
            }
            let json = parse(&path, &text)?;
            let config = &json["workspaces"];
            let Some(globs) = config.as_array().or_else(|| config["packages"].as_array()) else {
                continue;
            };
            let directory = path.parent().unwrap_or(root);
            let ancestor = directory != root && root.starts_with(directory);
            let mut member_scopes = Vec::new();
            let mut patterns = Vec::new();
            for pattern in globs.iter().filter_map(Value::as_str) {
                let include = !pattern.starts_with('!');
                let pattern = pattern
                    .trim_start_matches('!')
                    .trim_start_matches("./")
                    .trim_end_matches('/');
                let glob = GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|error| DcuError::ManifestParse {
                        path: path.clone(),
                        detail: error.to_string(),
                    })?;
                patterns.push((glob.compile_matcher(), include));
                if (!complete || ancestor) && include {
                    let prefix: PathBuf = pattern
                        .split('/')
                        .take_while(|part| !part.contains(['*', '?', '[', '{']))
                        .collect();
                    member_scopes.push(directory.join(prefix));
                }
            }
            let workspace = Workspace {
                root: directory.to_owned(),
                patterns,
                versions: HashMap::new(),
            };
            if ancestor {
                if !selected
                    .keys()
                    .any(|path| path.starts_with(root) && workspace.contains(path))
                {
                    continue;
                }
                // Context only. Never add the ancestor or its other members
                // to the CLI's list of manifests to resolve or update.
                directory.clone_into(&mut scan_root);
                scopes.extend(member_scopes);
                workspaces.insert(0, workspace);
                break;
            }
            scopes.extend(member_scopes);
            workspaces.push(workspace);
        }
        if workspaces.is_empty() {
            return Ok(Self::default());
        }
        let mut candidates = Vec::new();
        if complete {
            candidates.extend(selected.keys().map(|p| p.to_path_buf()));
        }
        if !scopes.is_empty() {
            candidates.extend(
                Scanner::scan_scoped_checked(&scan_root, &scopes)?
                    .into_iter()
                    .filter(|m| {
                        m.kind == ManifestKind::PackageJson
                            && !(complete && selected.contains_key(m.path.as_path()))
                    })
                    .map(|m| m.path),
            );
        }
        for workspace in &mut workspaces {
            workspace.collect_versions(&candidates, &selected, &identity)?;
        }
        Ok(Self(workspaces))
    }

    /// Remove only dependencies satisfied by a declared local member.
    pub fn retain_external(&self, manifest: &Path, deps: &mut Vec<DependencySpec>) {
        let workspace = self
            .0
            .iter()
            .rev()
            .find(|ws| manifest.parent() == Some(ws.root.as_path()) || ws.contains(manifest));
        if let Some(ws) = workspace {
            // Siblings often share a requirement. Reuse one parsed range from
            // a removed link, checking each package's own versions as usual.
            let mut previous: Option<(String, Range)> = None;
            deps.retain_mut(|dep| {
                let Some(versions) = ws.versions.get(&dep.name) else {
                    return true;
                };
                let matches = |range: &Range| versions.iter().any(|v| range.satisfies(v));
                if let Some((req, range)) = &previous
                    && req == &dep.current_req
                {
                    return !matches(range);
                }
                if let Ok(range) = Range::parse(&dep.current_req)
                    && matches(&range)
                {
                    previous = Some((std::mem::take(&mut dep.current_req), range));
                    return false;
                }
                true
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dependency_check_updates_core::DependencySection;

    #[test]
    fn invalid_workspace_metadata_is_not_silently_treated_as_external() {
        let path = Path::new("root/package.json");
        for text in [r#"{"workspaces":["["]}"#, r#"{"workspaces": ["pkg"]"#] {
            let found = NpmWorkspaces::discover(Path::new("root"), [(path, text)], true);
            assert!(matches!(found, Err(DcuError::ManifestParse { .. })));
        }
        assert!(matches!(
            read(Path::new(""), &HashMap::new()),
            Err(DcuError::Io { .. })
        ));
    }

    #[test]
    fn cached_and_uncached_members_follow_the_same_version_checks() {
        let root = Path::new("root/package.json");
        let member = Path::new("root/packages/pkg/package.json");
        let missing = Path::new("root/packages/noversion/package.json");
        let invalid = Path::new("root/packages/invalid/package.json");
        let workspaces = NpmWorkspaces::discover_with_identities(
            Path::new("root"),
            [
                (root, r#"{"workspaces":["packages/*"]}"#),
                (member, r#"{"name":"cached","version":"1.2.3"}"#),
                (missing, r#"{"name":"missing"}"#),
                (invalid, r#"{"name":"invalid","version":"oops"}"#),
            ],
            true,
            |path| (path == member).then_some(("cached", "1.2.3")),
        )
        .unwrap();
        let versions = &workspaces.0[0].versions;
        assert_eq!(versions.len(), 1);
        assert_eq!(versions["cached"], [Version::parse("1.2.3").unwrap()]);
    }

    #[test]
    fn uncached_member_parse_errors_still_name_the_broken_manifest() {
        let root = Path::new("root/package.json");
        let cached = Path::new("root/packages/known/package.json");
        let broken = Path::new("root/packages/broken/package.json");
        let result = NpmWorkspaces::discover_with_identities(
            Path::new("root"),
            [
                (root, r#"{"workspaces":["packages/*"]}"#),
                (cached, r#"{"name":"known","version":"1.0.0"}"#),
                (broken, r#"{"name":"broken","version":"#),
            ],
            true,
            |path| (path == cached).then_some(("known", "1.0.0")),
        );
        assert!(matches!(result, Err(DcuError::ManifestParse { path, .. }) if path == broken));
    }

    #[test]
    fn repeated_ranges_still_check_each_members_version() {
        let root = Path::new("root/package.json");
        let workspaces = NpmWorkspaces::discover(
            Path::new("root"),
            [
                (root, r#"{"workspaces":["*"]}"#),
                (
                    Path::new("root/a/package.json"),
                    r#"{"name":"a","version":"1.0.0"}"#,
                ),
                (
                    Path::new("root/b/package.json"),
                    r#"{"name":"b","version":"2.0.0"}"#,
                ),
                (
                    Path::new("root/c/package.json"),
                    r#"{"name":"c","version":"1.5.0"}"#,
                ),
            ],
            true,
        )
        .unwrap();
        let mut deps = crate::dependencies_from_json(serde_json::json!({
            "dependencies":{"a":"^1","outside":"^1","b":"^1","c":"^1"},
            "devDependencies":{"b":"^2","c":"^2"}
        }));
        workspaces.retain_external(root, &mut deps);
        let actual: Vec<_> = deps
            .iter()
            .map(|d| (d.name.as_str(), d.current_req.as_str()))
            .collect();
        assert_eq!(actual, [("outside", "^1"), ("b", "^1"), ("c", "^2")]);
    }

    #[test]
    fn workspace_linking_respects_glob_depth_and_heads_of_independent_projects() {
        let root = Path::new("root/package.json");
        let member = Path::new("root/packages/one/package.json");
        let nested = Path::new("root/packages/one/example/package.json");
        let workspaces = NpmWorkspaces::discover(
            Path::new("root"),
            [
                (root, r#"{"workspaces":["packages/*"]}"#),
                (member, r#"{"name":"@scope/pkg","version":"1.2.3"}"#),
                (
                    nested,
                    r#"{"description":"mentions workspaces but is independent"}"#,
                ),
            ],
            true,
        )
        .unwrap();
        let mut deps = vec![DependencySpec {
            name: "@scope/pkg".into(),
            current_req: ">=1.0.0 <2.0.0".into(),
            section: DependencySection::Dependencies,
            path_version: None,
        }];
        workspaces.retain_external(nested, &mut deps);
        assert_eq!(deps.len(), 1);
        workspaces.retain_external(root, &mut deps);
        assert!(deps.is_empty());
    }
}
