//! Shared HTTP client construction for the registry clients.
//!
//! Every ecosystem registry (npm, crates.io, `PyPI`, GitHub) builds a
//! `reqwest::Client` with the same timeout and user-agent. Centralising the
//! builder here keeps that configuration in one place; the concurrency ceiling
//! is exposed as a constant because each registry wraps the client in its own
//! [`tokio::sync::Semaphore`].

use std::future::Future;
use std::time::Duration;

use reqwest::Client;

use crate::error::DcuError;
use crate::types::{DependencySpec, ResolvedVersion};

/// Default ceiling on concurrent in-flight registry requests.
///
/// GitHub's registry uses a lower limit (its unauthenticated rate budget is
/// only 60 req/hr); it defines its own constant rather than using this one.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 10;

/// Default per-request timeout, in seconds.
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

/// Initialize the TLS provider for clients built with `rustls-no-provider`.
/// An application that already installed a provider keeps its original choice.
pub fn install_default_tls_provider() {
    #[allow(
        deprecated,
        reason = "Keep the existing ring provider on supported targets"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Build the shared `reqwest::Client` used by every registry.
///
/// Applies the default timeout and a `dependency-check-updates/<version>`
/// user-agent.
///
/// # Panics
///
/// Panics if the client cannot be built. With the fixed configuration used
/// here this never happens in practice — a failure would indicate a broken
/// TLS backend at the platform level, not a recoverable runtime condition.
#[must_use]
pub fn build_client() -> Client {
    build_client_with_redirects(reqwest::redirect::Policy::limited(10))
}

pub(crate) fn build_client_with_redirects(policy: reqwest::redirect::Policy) -> Client {
    Client::builder()
        .redirect(policy)
        .timeout(Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS))
        .user_agent(concat!(
            "dependency-check-updates/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .expect("failed to create HTTP client")
}

/// Send a pre-built request and verify the HTTP status in one step.
///
/// Centralises the two-step pattern that every registry repeats:
///
/// 1. `.send().await` — maps a network error to
///    `DcuError::RegistryLookup { package, detail: e.to_string() }`.
/// 2. `!response.status().is_success()` — maps a non-2xx status to
///    `DcuError::RegistryLookup { package, detail: "HTTP <status>" }`.
///
/// URL construction, headers, and semaphore acquisition remain in each
/// registry's own `fetch_*` method; only the send + status-check is shared.
///
/// # Errors
///
/// Returns `DcuError::RegistryLookup` on a network failure or a non-2xx
/// HTTP status.
pub async fn send_checked(
    request: reqwest::RequestBuilder,
    package: &str,
) -> Result<reqwest::Response, DcuError> {
    let response = request.send().await.map_err(|e| DcuError::RegistryLookup {
        package: package.to_owned(),
        detail: e.to_string(),
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(DcuError::RegistryLookup {
            package: package.to_owned(),
            detail: format!("HTTP {status}"),
        });
    }

    Ok(response)
}

/// Drive a batch of per-dependency resolutions concurrently while preserving
/// the input ordering.
///
/// Use this for independent lookups. For package metadata shared across
/// requirements, use [`crate::version::resolve_packages`].
///
/// `join_all` preserves the source order of the iterator, so callers can rely
/// on `result[i].0 == i` and no post-sort is needed.
pub async fn resolve_batch_concurrent<'a, F, Fut>(
    deps: &'a [DependencySpec],
    resolve_one: F,
) -> Vec<(usize, Result<ResolvedVersion, DcuError>)>
where
    F: Fn(&'a DependencySpec) -> Fut,
    Fut: Future<Output = Result<ResolvedVersion, DcuError>>,
{
    futures_util::future::join_all(deps.iter().enumerate().map(|(idx, dep)| {
        let fut = resolve_one(dep);
        async move { (idx, fut.await) }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    #[tokio::test]
    async fn independent_lookups_keep_input_indices_when_the_first_finishes_last() {
        let deps = ["slow", "missing"].map(|name| DependencySpec {
            name: name.into(),
            current_req: "1.0.0".into(),
            section: crate::DependencySection::Dependencies,
            path_version: None,
        });
        let completed = tokio::sync::Notify::new();
        let results = resolve_batch_concurrent(&deps, |dep| async {
            if dep.name == "missing" {
                completed.notify_one();
                return Err(DcuError::RegistryLookup {
                    package: dep.name.clone(),
                    detail: "HTTP 404".into(),
                });
            }
            completed.notified().await;
            Ok(ResolvedVersion {
                latest: Some("2.0.0".into()),
                selected: Some("1.0.1".into()),
            })
        })
        .await;
        let [
            (0, Ok(found)),
            (1, Err(DcuError::RegistryLookup { package, detail })),
        ] = results.as_slice()
        else {
            panic!("unexpected lookup order: {results:?}");
        };
        assert_eq!(found.selected.as_deref(), Some("1.0.1"));
        assert_eq!(package, "missing");
        assert_eq!(detail, "HTTP 404");
    }

    #[tokio::test]
    async fn checked_requests_preserve_success_and_report_http_and_network_failures() {
        install_default_tls_provider();
        let server = MockServer::start().await;
        Mock::given(path("/ok"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(path("/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = build_client();
        assert!(
            send_checked(client.get(format!("{}/ok", server.uri())), "pkg")
                .await
                .unwrap()
                .status()
                .is_success()
        );
        assert!(
            send_checked(client.get(format!("{}/missing", server.uri())), "pkg")
                .await
                .unwrap_err()
                .to_string()
                .contains("404")
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        assert!(
            send_checked(client.get(format!("http://{address}/")), "pkg")
                .await
                .is_err()
        );
    }
}
