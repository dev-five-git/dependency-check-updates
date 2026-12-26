//! Core domain types shared across every ecosystem crate: manifest kinds,
//! dependency sections, version targets, and the parsed/resolved/planned
//! value objects that flow through the scan → resolve → patch pipeline.

use std::path::PathBuf;

/// The kind of package manifest file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManifestKind {
    /// Node.js `package.json`.
    PackageJson,
    /// Rust `Cargo.toml`.
    CargoToml,
    /// Python `pyproject.toml`.
    PyProjectToml,
    /// GitHub Actions workflow (`.github/workflows/*.yml` /`*.yaml`) or
    /// composite action definition (`action.yml` / `action.yaml`).
    GitHubWorkflow,
    /// Docker build definition (`Dockerfile`, `Dockerfile.<suffix>`,
    /// `<prefix>.Dockerfile`).
    Dockerfile,
    /// Docker Compose project file (`compose.y(a)ml`,
    /// `docker-compose.y(a)ml`, and their `.<profile>.` variants).
    DockerCompose,
    /// Gradle Groovy or Kotlin build/settings scripts.
    Gradle,
    /// Gradle version catalog.
    GradleCatalog,
    /// Project Gradle properties (version references only).
    GradleProperties,
    /// Gradle distribution and optional checksum.
    GradleWrapper,
    /// Project development tool pins and channels.
    ToolVersions,
}

impl ManifestKind {
    /// Detect manifest kind from a file path.
    ///
    /// GitHub workflow detection requires the parent directory context because
    /// arbitrary `*.yml` files exist throughout repos and only files under
    /// `.github/workflows/` or named `action.yml`/`action.yaml` are treated as
    /// workflow manifests. Docker manifests, by contrast, are recognised by
    /// file name alone — `Dockerfile` and `compose.yaml` mean the same thing
    /// wherever they sit in the tree.
    #[must_use]
    pub fn from_path(path: &std::path::Path) -> Option<Self> {
        let file_name = path.file_name()?.to_str()?;
        match file_name {
            "package.json" => Some(Self::PackageJson),
            "build.gradle" | "build.gradle.kts" | "settings.gradle" | "settings.gradle.kts" => {
                Some(Self::Gradle)
            }
            "libs.versions.toml" if path.parent()?.file_name()?.to_str()? == "gradle" => {
                Some(Self::GradleCatalog)
            }
            "gradle.properties" => Some(Self::GradleProperties),
            "gradle-wrapper.properties" => Some(Self::GradleWrapper),
            ".nvmrc"
            | ".node-version"
            | "rust-toolchain"
            | "rust-toolchain.toml"
            | ".tool-versions"
            | "mise.toml"
            | ".mise.toml" => Some(Self::ToolVersions),
            "Cargo.toml" => Some(Self::CargoToml),
            "pyproject.toml" => Some(Self::PyProjectToml),
            "action.yml" | "action.yaml" => Some(Self::GitHubWorkflow),
            _ => {
                // Docker file names are position-independent, so they are
                // tried before the parent-directory-sensitive workflow check.
                if is_dockerfile_name(file_name) {
                    return Some(Self::Dockerfile);
                }
                let is_yaml = matches!(
                    path.extension().and_then(|s| s.to_str()),
                    Some("yml" | "yaml")
                );
                if is_yaml && is_compose_name(file_name) {
                    return Some(Self::DockerCompose);
                }
                let parent = path.parent();
                // Workflow YAMLs live in `.github/workflows/`.
                if is_yaml
                    && parent.and_then(|p| p.file_name()).and_then(|s| s.to_str())
                        == Some("workflows")
                    && parent
                        .and_then(std::path::Path::parent)
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        == Some(".github")
                {
                    Some(Self::GitHubWorkflow)
                } else {
                    None
                }
            }
        }
    }
}

/// Whether `file_name` names a Docker build definition.
///
/// Accepts the three conventions Docker tooling itself understands:
/// `Dockerfile`, the `Dockerfile.<suffix>` form (`Dockerfile.dev`), and the
/// `<prefix>.Dockerfile` form (`api.Dockerfile`) that editors use for syntax
/// highlighting. Matching is case-sensitive because `docker build` resolves
/// the default file name case-sensitively on Linux, and a lowercase
/// `dockerfile` in a repo is far more likely to be prose than a build file.
fn is_dockerfile_name(file_name: &str) -> bool {
    file_name == "Dockerfile"
        || file_name.starts_with("Dockerfile.")
        || file_name.ends_with(".Dockerfile")
}

/// Whether `file_name` (already known to carry a `.yml`/`.yaml` extension)
/// names a Compose project file.
///
/// Covers the modern `compose.yaml` spelling, the legacy `docker-compose.yml`
/// one, and the profile-suffixed variants of both
/// (`docker-compose.override.yml`, `compose.prod.yaml`). The stem check is
/// exact-or-dot-prefixed so unrelated files such as `composer.yml` are not
/// swept in.
fn is_compose_name(file_name: &str) -> bool {
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _ext)| stem);
    ["compose", "docker-compose"]
        .iter()
        .any(|base| stem == *base || stem.starts_with(&format!("{base}.")))
}

impl std::fmt::Display for ManifestKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PackageJson => write!(f, "package.json"),
            Self::CargoToml => write!(f, "Cargo.toml"),
            Self::PyProjectToml => write!(f, "pyproject.toml"),
            Self::GitHubWorkflow => write!(f, "GitHub workflow"),
            Self::Dockerfile => write!(f, "Dockerfile"),
            Self::DockerCompose => write!(f, "Docker Compose"),
            Self::Gradle => write!(f, "Gradle"),
            Self::GradleCatalog => write!(f, "Gradle version catalog"),
            Self::GradleProperties => write!(f, "Gradle properties"),
            Self::GradleWrapper => write!(f, "Gradle wrapper"),
            Self::ToolVersions => write!(f, "Development tools"),
        }
    }
}

/// A reference to a manifest file on disk.
#[derive(Debug, Clone)]
pub struct ManifestRef {
    /// Filesystem path to the manifest.
    pub path: PathBuf,
    /// Which manifest format this file is.
    pub kind: ManifestKind,
}

/// Which dependency section a dependency belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DependencySection {
    /// Node.js `dependencies` and Poetry `[tool.poetry.dependencies]`.
    Dependencies,
    /// Node.js `devDependencies`, Poetry `[tool.poetry.dev-dependencies]`, and PEP 735 `[dependency-groups]`.
    DevDependencies,
    /// Node.js `peerDependencies`.
    PeerDependencies,
    /// Node.js `optionalDependencies` and PEP 621 `[project.optional-dependencies]`.
    OptionalDependencies,
    /// Rust `[build-dependencies]` and Python `[build-system] requires`.
    BuildDependencies,
    /// Rust `[workspace.dependencies]`.
    WorkspaceDependencies,
    /// Python `[project] dependencies`.
    ProjectDependencies,
    /// GitHub Actions `uses:` directives in workflows / composite actions.
    GitHubActions,
    /// Container image references: Dockerfile `FROM` instructions and the
    /// `image:` key of Compose services / workflow job containers.
    DockerImage,
    /// Maven artifact declarations.
    Maven,
    /// Gradle plugin marker declarations.
    GradlePlugin,
    /// Android compile/target SDK levels, never minSdk.
    AndroidSdk,
    /// Project tool version pins (not support ranges).
    Toolchain,
}

impl DependencySection {
    /// Human-readable label for this section.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Dependencies => "dependencies",
            Self::DevDependencies => "devDependencies",
            Self::PeerDependencies => "peerDependencies",
            Self::OptionalDependencies => "optionalDependencies",
            Self::BuildDependencies => "build-dependencies",
            Self::WorkspaceDependencies => "workspace.dependencies",
            Self::ProjectDependencies => "project.dependencies",
            Self::GitHubActions => "uses",
            Self::DockerImage => "image",
            Self::Maven => "maven",
            Self::GradlePlugin => "plugins",
            Self::AndroidSdk => "android-sdk",
            Self::Toolchain => "toolchain",
        }
    }
}

impl std::fmt::Display for DependencySection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.label())
    }
}

/// A dependency found in a manifest file.
#[derive(Debug, Clone)]
pub struct DependencySpec {
    /// Package name as written in the manifest.
    pub name: String,
    /// Current version requirement string (range prefix preserved).
    pub current_req: String,
    /// Section the dependency was found in.
    pub section: DependencySection,
    /// For a local **path dependency** that also declares a `version`
    /// (e.g. Cargo's `dep = { path = "../dep", version = "0.2.0" }`), this
    /// holds the version resolved from the local crate's own manifest — the
    /// source of truth for what the `version` field should be synced to.
    ///
    /// `None` for ordinary registry dependencies, which resolve their target
    /// version from the package registry (`crates.io`, `npm`, `PyPI`) instead.
    pub path_version: Option<String>,
}

/// The target level for version updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetLevel {
    /// Only patch version bumps (e.g., 1.0.1 -> 1.0.2)
    Patch,
    /// Minor version bumps (e.g., 1.0.0 -> 1.1.0)
    Minor,
    /// Latest stable version (default)
    #[default]
    Latest,
    /// Most recently published version by date
    Newest,
    /// Highest version number
    Greatest,
}

impl std::fmt::Display for TargetLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Patch => write!(f, "patch"),
            Self::Minor => write!(f, "minor"),
            Self::Latest => write!(f, "latest"),
            Self::Newest => write!(f, "newest"),
            Self::Greatest => write!(f, "greatest"),
        }
    }
}

impl std::str::FromStr for TargetLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "patch" => Ok(Self::Patch),
            "minor" => Ok(Self::Minor),
            "latest" => Ok(Self::Latest),
            "newest" => Ok(Self::Newest),
            "greatest" => Ok(Self::Greatest),
            other => Err(format!("unknown target level: {other}")),
        }
    }
}

/// Resolved version information from a registry.
#[derive(Debug, Clone)]
pub struct ResolvedVersion {
    /// The latest version available (dist-tags.latest for npm).
    pub latest: Option<String>,
    /// The selected version based on target level.
    pub selected: Option<String>,
}

/// A planned update for a single dependency.
#[derive(Debug, Clone)]
pub struct PlannedUpdate {
    /// Package name being updated.
    pub name: String,
    /// Section the dependency lives in.
    pub section: DependencySection,
    /// Current version requirement string.
    pub from: String,
    /// New version requirement string to write.
    pub to: String,
}

/// The type of version bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpType {
    /// Major version change (e.g. `1.x → 2.x`).
    Major,
    /// Minor version change (e.g. `1.0 → 1.1`).
    Minor,
    /// Patch version change (e.g. `1.0.0 → 1.0.1`).
    Patch,
}

#[cfg(test)]
mod tests {
    #[test]
    fn project_manifest_names_are_distinct_and_human_readable() {
        for (kind, label) in [
            (super::ManifestKind::GradleCatalog, "Gradle version catalog"),
            (super::ManifestKind::GradleProperties, "Gradle properties"),
            (super::ManifestKind::GradleWrapper, "Gradle wrapper"),
            (super::ManifestKind::ToolVersions, "Development tools"),
        ] {
            assert_eq!(kind.to_string(), label);
        }
    }
    use super::*;
    use rstest::rstest;
    use std::str::FromStr;

    /// Detection of [`ManifestKind`] from a file path. `None` cases prove that
    /// random `.yml` files outside `.github/workflows/` and unknown extensions
    /// are ignored — the central guarantee of the dispatcher.
    #[rstest]
    #[case::package_json("package.json", Some(ManifestKind::PackageJson))]
    #[case::cargo_toml("Cargo.toml", Some(ManifestKind::CargoToml))]
    #[case::pyproject_toml("pyproject.toml", Some(ManifestKind::PyProjectToml))]
    #[case::workflow_yml(".github/workflows/CI.yml", Some(ManifestKind::GitHubWorkflow))]
    #[case::workflow_yaml(".github/workflows/release.yaml", Some(ManifestKind::GitHubWorkflow))]
    #[case::action_yml(".github/actions/setup/action.yml", Some(ManifestKind::GitHubWorkflow))]
    #[case::action_yaml("path/to/action.yaml", Some(ManifestKind::GitHubWorkflow))]
    #[case::nested_workflow("repo/.github/workflows/test.yml", Some(ManifestKind::GitHubWorkflow))]
    #[case::unknown_extension("unknown.txt", None)]
    // Docker build definitions are recognised by file name alone, anywhere in
    // the tree — all three spellings `docker build -f` accepts.
    #[case::dockerfile_plain("Dockerfile", Some(ManifestKind::Dockerfile))]
    #[case::dockerfile_suffixed("Dockerfile.dev", Some(ManifestKind::Dockerfile))]
    #[case::dockerfile_prefixed("apps/api.Dockerfile", Some(ManifestKind::Dockerfile))]
    #[case::dockerfile_nested("services/web/Dockerfile", Some(ManifestKind::Dockerfile))]
    // Compose files: both spellings, both extensions, profile variants.
    #[case::compose_legacy("docker-compose.yml", Some(ManifestKind::DockerCompose))]
    #[case::compose_modern("compose.yaml", Some(ManifestKind::DockerCompose))]
    #[case::compose_override("docker-compose.override.yml", Some(ManifestKind::DockerCompose))]
    #[case::compose_profile("compose.prod.yaml", Some(ManifestKind::DockerCompose))]
    // Guards against over-matching: a lowercase prose file and a similarly
    // named-but-unrelated YAML must stay unrecognised.
    #[case::lowercase_dockerfile_ignored("dockerfile", None)]
    #[case::composer_yml_ignored("composer.yml", None)]
    fn manifest_kind_from_path_cases(#[case] path: &str, #[case] expected: Option<ManifestKind>) {
        assert_eq!(
            ManifestKind::from_path(std::path::Path::new(path)),
            expected
        );
    }

    /// [`Display`] strings used by user-facing CLI output for every manifest
    /// kind.
    #[rstest]
    #[case::package_json(ManifestKind::PackageJson, "package.json")]
    #[case::cargo_toml(ManifestKind::CargoToml, "Cargo.toml")]
    #[case::pyproject_toml(ManifestKind::PyProjectToml, "pyproject.toml")]
    #[case::github_workflow(ManifestKind::GitHubWorkflow, "GitHub workflow")]
    #[case::dockerfile(ManifestKind::Dockerfile, "Dockerfile")]
    #[case::docker_compose(ManifestKind::DockerCompose, "Docker Compose")]
    fn manifest_kind_display_cases(#[case] kind: ManifestKind, #[case] expected: &str) {
        assert_eq!(kind.to_string(), expected);
    }

    /// [`TargetLevel::from_str`] is case-insensitive and rejects unknown
    /// values with a message that explains itself (`expected = None` cases).
    #[rstest]
    #[case::lower_patch("patch", Some(TargetLevel::Patch))]
    #[case::upper_latest("LATEST", Some(TargetLevel::Latest))]
    #[case::mixed_minor("MiNoR", Some(TargetLevel::Minor))]
    #[case::invalid_value("invalid", None)]
    fn target_level_from_str_cases(#[case] input: &str, #[case] expected: Option<TargetLevel>) {
        let result = TargetLevel::from_str(input);
        if let Some(level) = expected {
            assert_eq!(result, Ok(level));
        } else {
            let err = result.expect_err("expected an error for unknown target");
            assert!(
                err.contains("unknown target level"),
                "error must mention `unknown target level`, got: {err}",
            );
        }
    }

    /// `Display(level).parse()` must round-trip back to the same variant for
    /// every supported target.
    #[rstest]
    #[case(TargetLevel::Patch)]
    #[case(TargetLevel::Minor)]
    #[case(TargetLevel::Latest)]
    #[case(TargetLevel::Newest)]
    #[case(TargetLevel::Greatest)]
    fn target_level_display_roundtrip(#[case] level: TargetLevel) {
        let displayed = level.to_string();
        let parsed = TargetLevel::from_str(&displayed).expect("display string must round-trip");
        assert_eq!(level, parsed);
    }

    /// `label()` is the wire-format identifier surfaced in JSON output and
    /// must match every section's canonical name.
    #[rstest]
    #[case::dependencies(DependencySection::Dependencies, "dependencies")]
    #[case::dev_dependencies(DependencySection::DevDependencies, "devDependencies")]
    #[case::peer_dependencies(DependencySection::PeerDependencies, "peerDependencies")]
    #[case::optional_dependencies(DependencySection::OptionalDependencies, "optionalDependencies")]
    #[case::build_dependencies(DependencySection::BuildDependencies, "build-dependencies")]
    #[case::workspace_dependencies(
        DependencySection::WorkspaceDependencies,
        "workspace.dependencies"
    )]
    #[case::project_dependencies(DependencySection::ProjectDependencies, "project.dependencies")]
    #[case::github_actions(DependencySection::GitHubActions, "uses")]
    #[case::docker_image(DependencySection::DockerImage, "image")]
    fn dependency_section_label_cases(#[case] section: DependencySection, #[case] expected: &str) {
        assert_eq!(section.label(), expected);
    }

    /// [`Display`] mirrors `label()` — this case set guards both forms from
    /// drifting apart.
    #[rstest]
    #[case::dependencies(DependencySection::Dependencies, "dependencies")]
    #[case::dev_dependencies(DependencySection::DevDependencies, "devDependencies")]
    #[case::peer_dependencies(DependencySection::PeerDependencies, "peerDependencies")]
    #[case::optional_dependencies(DependencySection::OptionalDependencies, "optionalDependencies")]
    #[case::build_dependencies(DependencySection::BuildDependencies, "build-dependencies")]
    #[case::workspace_dependencies(
        DependencySection::WorkspaceDependencies,
        "workspace.dependencies"
    )]
    #[case::project_dependencies(DependencySection::ProjectDependencies, "project.dependencies")]
    fn dependency_section_display_cases(
        #[case] section: DependencySection,
        #[case] expected: &str,
    ) {
        assert_eq!(section.to_string(), expected);
    }
}
