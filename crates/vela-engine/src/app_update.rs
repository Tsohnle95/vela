//! GitHub Releases update check.
//!
//! Source checks published GitHub releases through `electron-updater` and
//! installs them through its signature-verified feed. Native keeps the same
//! read-only check boundary: the engine asks the public Releases API for the
//! latest published tag, compares it with this build's version and reports a
//! status. Downloading and installing a release remains owned by packaging.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::time::Duration;

/// The published repository this application follows.
pub const RELEASE_REPOSITORY: &str = "Tsohnle95/vela";
/// Tests and local probes may point the check at a fixture server.
pub const RELEASE_API_ENV: &str = "VELA_RELEASE_API";
const MAX_RELEASE_BODY: u64 = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppUpdateState {
    /// The running build does not follow release updates.
    Disabled,
    /// The latest published release is this version or older.
    Current,
    /// A newer published release exists.
    Available,
    /// The check could not complete or returned unusable data.
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateStatus {
    pub state: AppUpdateState,
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl AppUpdateStatus {
    pub fn disabled(current_version: impl Into<String>) -> Self {
        Self {
            state: AppUpdateState::Disabled,
            current_version: current_version.into(),
            latest_version: None,
            release_url: None,
            message: Some(
                "GitHub release updates are disabled in local development and test builds.".into(),
            ),
        }
    }

    fn blocked(current_version: &str, message: impl Into<String>) -> Self {
        Self {
            state: AppUpdateState::Blocked,
            current_version: current_version.to_owned(),
            latest_version: None,
            release_url: None,
            message: Some(message.into()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: Option<String>,
    html_url: Option<String>,
    draft: Option<bool>,
    prerelease: Option<bool>,
}

/// The Releases endpoint this build follows. `VELA_RELEASE_API` overrides it
/// for fixture tests and local probes.
pub fn release_api_url() -> String {
    std::env::var(RELEASE_API_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            format!("https://api.github.com/repos/{RELEASE_REPOSITORY}/releases/latest")
        })
}

/// Parse a GitHub release body into `(tag, html_url)`. Drafts and prereleases
/// are not deliverable updates, matching `allowPrerelease = false`.
pub fn parse_latest_release(body: &str) -> Result<Option<(String, Option<String>)>, String> {
    let release: LatestRelease = serde_json::from_str(body)
        .map_err(|error| format!("GitHub returned an unreadable release: {error}"))?;
    if release.draft == Some(true) || release.prerelease == Some(true) {
        return Ok(None);
    }
    let tag = release
        .tag_name
        .as_deref()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| "GitHub returned a release without a version tag.".to_owned())?;
    let url = release
        .html_url
        .as_deref()
        .map(str::trim)
        .filter(|url| url.starts_with("https://"))
        .map(str::to_owned);
    Ok(Some((tag.to_owned(), url)))
}

/// Numeric dotted version segments. A leading `v` and any `-prerelease` or
/// `+build` suffix are ignored, like `electron-updater`'s normalized versions.
fn version_parts(version: &str) -> Option<Vec<u64>> {
    let version = version.trim().trim_start_matches(['v', 'V']);
    let core = version.split(['-', '+']).next().unwrap_or_default();
    if core.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in core.split('.') {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse().ok()?);
    }
    Some(parts)
}

fn compare_parts(left: &[u64], right: &[u64]) -> Ordering {
    let length = left.len().max(right.len());
    for index in 0..length {
        let left = left.get(index).copied().unwrap_or(0);
        let right = right.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

/// Whether `latest` is a newer release than `current`. An unparseable newest
/// tag is an error so the UI can surface a blocked check instead of guessing.
pub fn is_newer_release(latest: &str, current: &str) -> Result<bool, String> {
    let latest_parts = version_parts(latest)
        .ok_or_else(|| format!("GitHub returned an unrecognized release version: {latest}"))?;
    let current_parts = version_parts(current)
        .ok_or_else(|| format!("This build has an unrecognized version: {current}"))?;
    Ok(compare_parts(&latest_parts, &current_parts) == Ordering::Greater)
}

/// Display form without a leading `v`.
pub fn normalize_version(version: &str) -> String {
    version
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned()
}

pub fn status_for_release(
    current: &str,
    tag: &str,
    release_url: Option<String>,
) -> AppUpdateStatus {
    match is_newer_release(tag, current) {
        Ok(true) => AppUpdateStatus {
            state: AppUpdateState::Available,
            current_version: current.to_owned(),
            latest_version: Some(normalize_version(tag)),
            release_url,
            message: None,
        },
        Ok(false) => AppUpdateStatus {
            state: AppUpdateState::Current,
            current_version: current.to_owned(),
            latest_version: Some(normalize_version(tag)),
            release_url,
            message: None,
        },
        Err(message) => AppUpdateStatus::blocked(current, message),
    }
}

async fn fetch_latest_release(
    api: &str,
    current: &str,
) -> Result<Option<(String, Option<String>)>, String> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(api)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", format!("Vela/{current}"))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("GitHub Releases returned {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RELEASE_BODY)
    {
        return Err("GitHub returned an oversized release response.".into());
    }
    let body = response.text().await.map_err(|error| error.to_string())?;
    parse_latest_release(&body)
}

/// Check a Releases endpoint. `api` is normally [`release_api_url`]; fixture
/// tests pass a local URL.
pub async fn check_release_at(api: &str, current: &str) -> AppUpdateStatus {
    match fetch_latest_release(api, current).await {
        Ok(Some((tag, url))) => status_for_release(current, &tag, url),
        Ok(None) => AppUpdateStatus::blocked(
            current,
            "The latest GitHub release is a draft or prerelease; Vela only follows published releases.",
        ),
        Err(detail) => AppUpdateStatus::blocked(
            current,
            format!("Could not check GitHub Releases for Vela updates: {detail}"),
        ),
    }
}

pub async fn check_release(current: &str) -> AppUpdateStatus {
    check_release_at(&release_api_url(), current).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_published_release_tags_and_urls() {
        let release = parse_latest_release(
            r#"{"tag_name":"v0.2.0","html_url":"https://github.com/Tsohnle95/vela/releases/tag/v0.2.0","draft":false,"prerelease":false}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(release.0, "v0.2.0");
        assert_eq!(
            release.1.as_deref(),
            Some("https://github.com/Tsohnle95/vela/releases/tag/v0.2.0")
        );
    }

    #[test]
    fn drafts_prereleases_and_incomplete_releases_are_not_updates() {
        assert_eq!(
            parse_latest_release(r#"{"tag_name":"v0.2.0","draft":true}"#).unwrap(),
            None
        );
        assert_eq!(
            parse_latest_release(r#"{"tag_name":"v0.2.0","prerelease":true}"#).unwrap(),
            None
        );
        assert!(parse_latest_release(r#"{"html_url":"https://example.com"}"#).is_err());
        assert!(parse_latest_release("not json").is_err());
        let no_url = parse_latest_release(r#"{"tag_name":"0.3.0"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(no_url.1, None);
    }

    #[test]
    fn version_comparison_handles_prefixes_and_missing_segments() {
        assert!(is_newer_release("v0.2.0", "0.1.0").unwrap());
        assert!(is_newer_release("0.1.1", "0.1").unwrap());
        assert!(is_newer_release("1.0", "0.9.9").unwrap());
        assert!(!is_newer_release("0.1.0", "0.1.0").unwrap());
        assert!(!is_newer_release("v0.0.9", "0.1.0").unwrap());
        assert!(is_newer_release("0.1.0-beta.2", "0.1.0").is_ok());
        assert!(is_newer_release("nightly", "0.1.0").is_err());
        assert!(is_newer_release("0.2.0", "dev").is_err());
        assert_eq!(normalize_version(" v0.2.0 "), "0.2.0");
    }

    #[test]
    fn release_statuses_report_available_current_and_blocked() {
        let available = status_for_release("0.1.0", "v0.2.0", Some("https://x".into()));
        assert_eq!(available.state, AppUpdateState::Available);
        assert_eq!(available.latest_version.as_deref(), Some("0.2.0"));
        assert_eq!(available.release_url.as_deref(), Some("https://x"));

        let current = status_for_release("0.2.0", "v0.2.0", None);
        assert_eq!(current.state, AppUpdateState::Current);
        assert_eq!(current.message, None);

        let blocked = status_for_release("0.1.0", "release-notes", None);
        assert_eq!(blocked.state, AppUpdateState::Blocked);
        assert!(blocked.message.unwrap().contains("unrecognized release version"));
    }

    #[tokio::test]
    async fn release_endpoint_fixture_reports_available_current_and_errors() {
        use axum::{Router, http::StatusCode, response::IntoResponse, routing::get};

        async fn latest() -> impl IntoResponse {
            r#"{"tag_name":"v9.9.9","html_url":"https://github.com/Tsohnle95/vela/releases/tag/v9.9.9","draft":false,"prerelease":false}"#
        }
        async fn current() -> impl IntoResponse {
            r#"{"tag_name":"v0.1.0","html_url":"https://github.com/Tsohnle95/vela/releases/tag/v0.1.0"}"#
        }
        let app = Router::new()
            .route("/latest", get(latest))
            .route("/current", get(current))
            .route(
                "/missing",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE.into_response() }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let available = check_release_at(&format!("http://{address}/latest"), "0.1.0").await;
        assert_eq!(available.state, AppUpdateState::Available);
        assert_eq!(available.latest_version.as_deref(), Some("9.9.9"));

        let current = check_release_at(&format!("http://{address}/current"), "0.1.0").await;
        assert_eq!(current.state, AppUpdateState::Current);

        let missing = check_release_at(&format!("http://{address}/missing"), "0.1.0").await;
        assert_eq!(missing.state, AppUpdateState::Blocked);
        assert!(missing.message.unwrap().contains("503"));
    }
}
