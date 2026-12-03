use crate::ffmpeg::{installed_version, is_dotted_number};
use serde::Serialize;
use std::cmp::Ordering;
use std::time::Duration;
use tauri::AppHandle;

const GYAN_RELEASE_URL: &str = "https://www.gyan.dev/ffmpeg/builds/release-version";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckResult {
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    pub is_git_build: bool,
    pub update_available: bool,
    pub status_message: String,
    pub error: Option<String>,
}

fn compare_numeric_versions(v1: &str, v2: &str) -> Ordering {
    let p1: Vec<u64> = v1
        .split('.')
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();
    let p2: Vec<u64> = v2
        .split('.')
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();

    let max_len = p1.len().max(p2.len());
    for i in 0..max_len {
        let a = *p1.get(i).unwrap_or(&0);
        let b = *p2.get(i).unwrap_or(&0);
        match a.cmp(&b) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

/// The latest release number, or (short status, details) describing the failure.
async fn fetch_latest() -> Result<String, (&'static str, String)> {
    const UNREACHABLE: &str = "Unable to check for updates";
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("FFMPEG-Toolkit/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| (UNREACHABLE, format!("Failed to initialize HTTP client: {}", e)))?;

    let response = client.get(GYAN_RELEASE_URL).send().await.map_err(|err| {
        let details = if err.is_timeout() {
            "Update check timed out while contacting gyan.dev. Please check your internet connection.".into()
        } else if err.is_connect() {
            "Could not connect to gyan.dev (you appear to be offline).".into()
        } else {
            format!("Network error while checking for updates: {}", err)
        };
        (UNREACHABLE, details)
    })?;
    if !response.status().is_success() {
        return Err(("Update server error", format!("gyan.dev returned HTTP status {}", response.status())));
    }
    let text = response
        .text()
        .await
        .map_err(|e| ("Failed to read update response", format!("Failed to read response text: {}", e)))?;
    parse_latest(&text)
        .ok_or(("Update server error", "gyan.dev returned something that isn't a version number.".into()))
}

/// A captive portal or error page can answer 200 with HTML; only accept a version.
fn parse_latest(body: &str) -> Option<String> {
    let v = body.trim();
    is_dotted_number(v).then(|| v.to_string())
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<UpdateCheckResult, String> {
    let (installed, latest) = tokio::join!(installed_version(&app), fetch_latest());
    let is_git_build = installed.as_ref().is_some_and(|(_, git)| *git);
    let installed_version = installed.map(|(v, _)| v);

    let (update_available, status_message, error) = match (&installed_version, &latest) {
        (_, Err((status, details))) => (false, status.to_string(), Some(details.clone())),
        (None, Ok(l)) => (true, format!("FFmpeg is not installed (latest release: {})", l), None),
        (Some(_), Ok(_)) if is_git_build => (false, "Git build, can't compare".to_string(), None),
        (Some(v), Ok(l)) if compare_numeric_versions(v, l) == Ordering::Less => {
            (true, format!("Update available: {} → {}", v, l), None)
        }
        _ => (false, "Up to date".to_string(), None),
    };
    Ok(UpdateCheckResult {
        installed_version,
        latest_version: latest.ok(),
        is_git_build,
        update_available,
        status_message,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_numeric_versions("7.1", "7.1.0"), Ordering::Equal);
        assert_eq!(compare_numeric_versions("7.9", "7.10"), Ordering::Less);
        assert_eq!(compare_numeric_versions("8.0", "7.1.1"), Ordering::Greater);
    }

    #[test]
    fn only_a_version_number_is_accepted() {
        assert_eq!(parse_latest("7.1.1
").as_deref(), Some("7.1.1"));
        assert_eq!(parse_latest("<!doctype html><title>Sign in</title>"), None);
        assert_eq!(parse_latest(""), None);
    }
}
