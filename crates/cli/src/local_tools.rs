//! Explicit read-only installed-tool inspection, with bounded command execution.
use crate::cli::Cli;
use crate::project::Entry;
use crate::report::{Item, LocalRow, RunReport, Status};
use crate::tool_registry::ToolRegistry;
use dependency_check_updates_core::{
    DcuError, DependencySection, DependencySpec, TargetLevel, pad_to_three_segments,
};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn probe(program: &str, args: &[&str]) -> Result<String, String> {
    let directory = tempfile::TempDir::new()
        .map_err(|e| format!("cannot create neutral probe directory: {e}"))?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(directory.path())
        .env("COREPACK_ENABLE_NETWORK", "0")
        .env("COREPACK_ENABLE_AUTO_PIN", "0")
        .env("COREPACK_ENABLE_PROJECT_SPEC", "0")
        .env("COREPACK_ENV_FILE", "0")
        .env("COREPACK_DEFAULT_TO_LATEST", "0")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "not installed".to_owned()
            } else {
                format!("version query failed: {e}")
            }
        })?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("version query failed or timed out after 5s".into());
            }
        }
    }
    let result = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    if !result.status.success() {
        return Err(format!("version query failed: {}", text.trim()));
    }
    parse_version(program, &text)
}

fn parse_version(program: &str, text: &str) -> Result<String, String> {
    if program == "node" {
        let raw = text.trim();
        let version = raw.strip_prefix('v').unwrap_or(raw);
        return semver::Version::parse(version)
            .map(|v| v.to_string())
            .map_err(|_| format!("unrecognized version output: {raw}"));
    }
    regex::Regex::new(r#"(?:^|[\s"])([0-9]+(?:\.[0-9]+){0,2})"#)
        .unwrap()
        .captures(text)
        .map(|c| c[1].to_owned())
        .ok_or_else(|| format!("unrecognized version output: {}", text.trim()))
}

pub(crate) async fn run(cli: &Cli, registry: &ToolRegistry) -> Result<RunReport, DcuError> {
    run_with_probe(cli, registry, probe).await
}

async fn resolve_installed(
    row: LocalRow,
    version: String,
    registry: &ToolRegistry,
    target: TargetLevel,
) -> LocalRow {
    let entry = Entry {
        requested: true,
        dep: DependencySpec {
            name: row.name.clone(),
            current_req: version,
            section: DependencySection::Toolchain,
            path_version: None,
        },
        span: None,
        reason: None,
        repositories: Vec::new(),
        integrity: None,
    };
    let resolved = registry.resolve(&entry, target).await;
    let version = entry.dep.current_req;
    match resolved {
        Ok(r) => LocalRow {
            status: version_status(&version, r.selected.as_deref()),
            installed: Some(version),
            latest: r.latest,
            selected: r.selected,
            ..row
        },
        Err(e) => LocalRow {
            installed: Some(version),
            reason: Some(e.to_string()),
            ..row
        },
    }
}

fn version_status(installed: &str, selected: Option<&str>) -> Status {
    let parse = |version: &str| semver::Version::parse(&pad_to_three_segments(version)).ok();
    match selected.and_then(parse).zip(parse(installed)) {
        Some((candidate, current)) if candidate > current => Status::Update,
        Some(_) => Status::Current,
        None => Status::Unverified,
    }
}

// npm installs Bun and pnpm as command shims on Windows. Only retry a
// missing executable, never an actual version-query failure.
fn probe_installed(
    program: &str,
    args: &[&str],
    windows: bool,
    probe_tool: impl Fn(&str, &[&str]) -> Result<String, String>,
) -> Result<String, String> {
    probe_tool(program, args).or_else(|e| match (windows, program, e.as_str()) {
        (true, "pnpm", "not installed") => probe_tool("pnpm.cmd", args),
        (true, "bun", "not installed") => probe_tool("bun.cmd", args),
        _ => Err(e),
    })
}

async fn run_with_probe<F>(
    cli: &Cli,
    registry: &ToolRegistry,
    probe_tool: F,
) -> Result<RunReport, DcuError>
where
    F: Fn(&str, &[&str]) -> Result<String, String> + Send + Sync + Copy + 'static,
{
    if cli.format == crate::cli::OutputFormat::JsonLegacy {
        return Err(crate::project::error(
            "json-legacy",
            "local tools require --format json or json-report",
        ));
    }
    let specs = [
        (
            "node",
            "node",
            vec!["--version"],
            "Node has no self-update command; use its official installer: https://nodejs.org/en/download",
        ),
        ("bun", "bun", vec!["--version"], "bun upgrade"),
        ("pnpm", "pnpm", vec!["--version"], "pnpm self-update"),
        ("rust", "rustc", vec!["--version"], "rustup update stable"),
        (
            "jdk",
            "java",
            vec!["-version"],
            "JDK has no self-update command; use the official installer or configured Adoptium repository: https://adoptium.net/installation",
        ),
    ];
    let mut rows = Vec::new();
    for (name, program, args, guide) in specs {
        if (!cli.filter.is_empty() && !cli.filter.iter().any(|f| name.contains(f)))
            || cli.reject.iter().any(|f| name.contains(f))
        {
            continue;
        }
        let installed = tokio::task::spawn_blocking(move || {
            probe_installed(program, &args, cfg!(windows), probe_tool)
        })
        .await
        .map_err(|e| crate::project::error(name, e.to_string()))?;
        let row = LocalRow {
            name: name.into(),
            scope: "local".into(),
            installed: None,
            latest: None,
            selected: None,
            status: Status::Failed,
            reason: None,
            update_command: guide.into(),
            updated: false,
        };
        rows.push(match installed {
            Ok(version) => resolve_installed(row, version, registry, cli.target).await,
            Err(reason) => LocalRow {
                status: if reason == "not installed" {
                    Status::Missing
                } else {
                    Status::Failed
                },
                reason: Some(reason),
                ..row
            },
        });
    }
    let report = RunReport {
        items: rows.into_iter().map(Item::Local).collect(),
        ..RunReport::default()
    };
    if cli.format.is_json() {
        report.print_json(cli.format)?;
    } else {
        for item in &report.items {
            if let Item::Local(row) = item {
                println!(
                    "{}: installed={} latest={} [{:?}]\n  {}",
                    row.name,
                    row.installed.as_deref().unwrap_or("unknown"),
                    row.latest.as_deref().unwrap_or("unknown"),
                    row.status,
                    row.reason.as_deref().unwrap_or(&row.update_command)
                );
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn windows_shims_only_retry_missing_package_managers() {
        let probe = |name: &str, _: &[&str]| match name {
            "bun.cmd" | "pnpm.cmd" => Ok(name.to_owned()),
            _ => Err("not installed".to_owned()),
        };
        for tool in ["bun", "pnpm"] {
            assert_eq!(
                probe_installed(tool, &[], true, probe).unwrap(),
                format!("{tool}.cmd")
            );
            assert!(probe_installed(tool, &[], false, probe).is_err());
        }
        assert!(probe_installed("node", &[], true, probe).is_err());
        assert_eq!(
            probe_installed("bun", &[], true, |program, _| Err(program.into())),
            Err("bun".into())
        );
    }

    #[test]
    fn node_version_accepts_the_cli_prefix_but_not_a_warning() {
        assert_eq!(parse_version("node", "v24.13.0\r\n ").unwrap(), "24.13.0");
        assert_eq!(parse_version("node", "24.13.0").unwrap(), "24.13.0");
        assert!(parse_version("node", "warning 12: failed").is_err());
        assert!(parse_version("node", "vv24.13.0").is_err());
    }

    #[tokio::test]
    async fn probe_worker_failure_identifies_the_tool() {
        dependency_check_updates_core::http::install_default_tls_provider();
        let cli = Cli::parse_from(["dcu", "--local-tools", "node"]);
        let error = run_with_probe(&cli, &ToolRegistry::new(), |_, _| panic!("probe failed"))
            .await
            .unwrap_err();
        let DcuError::RegistryLookup { package, detail } = error else {
            panic!("expected a tool-specific error")
        };
        assert_eq!(package, "node");
        assert!(detail.contains("probe failed"), "{detail}");
    }

    #[tokio::test]
    async fn local_reports_use_fixed_metadata_and_never_confuse_missing_failed_and_current() {
        use crate::tool_registry::Endpoints;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        dependency_check_updates_core::http::install_default_tls_provider();
        let server = MockServer::start().await;
        Mock::given(path("/node"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version":"v22.0.0", "lts":"Fixed"}
            ])))
            .mount(&server)
            .await;
        let registry = ToolRegistry::with_endpoints(Endpoints {
            node: format!("{}/node", server.uri()),
            ..Endpoints::default()
        });
        for (installed, expected) in [
            (Ok("20.0.0"), Status::Update),
            (Ok("22.0.0"), Status::Current),
            (Ok("unparseable"), Status::Unverified),
            (Err("not installed"), Status::Missing),
            (Err("version query failed"), Status::Failed),
        ] {
            let cli = Cli::parse_from(["dcu", "--local-tools", "node"]);
            let report = run_with_probe(&cli, &registry, move |_, _| {
                installed.map(str::to_owned).map_err(str::to_owned)
            })
            .await
            .unwrap();
            let Item::Local(row) = &report.items[0] else {
                panic!("expected local item")
            };
            assert_eq!(row.status, expected);
            assert!(!row.updated);
        }
        let cli = Cli::parse_from([
            "dcu",
            "--local-tools",
            "node",
            "--reject",
            "node",
            "--format",
            "json",
        ]);
        assert!(
            run_with_probe(&cli, &registry, |_, _| panic!("filtered tool was probed"))
                .await
                .unwrap()
                .items
                .is_empty()
        );
        let cli = Cli::parse_from(["dcu", "--local-tools", "node", "--format", "json-legacy"]);
        assert!(
            run_with_probe(&cli, &registry, |_, _| panic!("legacy tool was probed"))
                .await
                .is_err()
        );
        let registry = ToolRegistry::with_endpoints(Endpoints {
            node: format!("{}/missing", server.uri()),
            ..Endpoints::default()
        });
        let cli = Cli::parse_from(["dcu", "--local-tools", "node", "--format", "json-report"]);
        let report = run_with_probe(&cli, &registry, |_, _| Ok("20.0.0".into()))
            .await
            .unwrap();
        let Item::Local(row) = &report.items[0] else {
            panic!("expected local item")
        };
        assert_eq!(row.status, Status::Failed);
        assert_eq!(row.installed.as_deref(), Some("20.0.0"));
        assert!(row.selected.is_none());
        assert!(row.reason.as_ref().unwrap().contains("404"));
    }
    #[test]
    fn missing_tool_is_reported() {
        assert_eq!(
            probe("dcu-intentionally-missing-tool-0d215b", &["--version"]).unwrap_err(),
            "not installed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_reports_command_failures_and_disables_automatic_installs() {
        assert!(
            probe("sh", &["-c", "exit 7"])
                .unwrap_err()
                .contains("version query failed")
        );
        assert!(
            probe("sh", &["-c", "printf unrecognized"])
                .unwrap_err()
                .contains("unrecognized version output")
        );
        let script = "test \"$COREPACK_ENABLE_NETWORK\" = 0 && test \"$COREPACK_ENABLE_PROJECT_SPEC\" = 0 && test \"$RUSTUP_AUTO_INSTALL\" = 0 && printf 'rustc 1.85.0'";
        assert_eq!(probe("sh", &["-c", script]).unwrap(), "1.85.0");
    }

    #[cfg(unix)]
    #[test]
    fn probe_times_out_without_waiting_for_a_hung_tool() {
        let started = Instant::now();
        assert!(
            probe("sh", &["-c", "exec sleep 30"])
                .unwrap_err()
                .contains("timed out")
        );
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[cfg(windows)]
    #[test]
    fn probe_reports_command_failures_and_disables_automatic_installs() {
        assert!(
            probe("cmd", &["/d", "/c", "exit 7"])
                .unwrap_err()
                .contains("version query failed")
        );
        let script = "if %COREPACK_ENABLE_NETWORK%==0 if %COREPACK_ENABLE_PROJECT_SPEC%==0 if %RUSTUP_AUTO_INSTALL%==0 echo rustc 1.85.0";
        assert_eq!(probe("cmd", &["/d", "/c", script]).unwrap(), "1.85.0");
    }
}
