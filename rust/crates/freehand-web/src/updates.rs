use anyhow::{ensure, Result};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::time::Duration;

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub(crate) enum Update {
    Available { latest: String },
    Current,
    Ahead,
    Unavailable,
}

fn endpoint() -> String {
    let project = env!("CARGO_PKG_REPOSITORY")
        .strip_prefix("https://github.com/")
        .expect("GitHub repository URL in Cargo.toml");
    format!("https://api.github.com/repos/{project}/releases/latest")
}

fn compare(release: Release, installed: &str) -> Result<Update> {
    ensure!(!release.draft && !release.prerelease, "unpublished release");
    let tag = release.tag_name;
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(&tag))?;
    ensure!(version.pre.is_empty(), "unstable release");
    Ok(match version.cmp_precedence(&Version::parse(installed)?) {
        Ordering::Greater => Update::Available {
            latest: version.to_string(),
        },
        Ordering::Equal => Update::Current,
        Ordering::Less => Update::Ahead,
    })
}

async fn latest(url: &str) -> Result<Release> {
    let mut response = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Freehand-Rust/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?;
    ensure!(response.status() == reqwest::StatusCode::OK, "GitHub error");
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(data.len() + chunk.len() <= 1024 * 1024, "oversize release");
        data.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&data)?)
}

pub(crate) async fn check() -> Update {
    latest(&endpoint())
        .await
        .and_then(|release| compare(release, freehand_core::VERSION))
        .unwrap_or(Update::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
        }
    }

    #[test]
    fn target_and_version_precedence() {
        assert_eq!(
            endpoint(),
            "https://api.github.com/repos/yopta-labs/freehand-rust/releases/latest"
        );
        assert_eq!(
            compare(release("v0.0.10"), "0.0.9").unwrap(),
            Update::Available {
                latest: "0.0.10".into()
            }
        );
        assert_eq!(
            compare(release("0.0.5"), "0.0.5+local").unwrap(),
            Update::Current
        );
        assert_eq!(compare(release("v0.0.4"), "0.0.5").unwrap(), Update::Ahead);
    }

    #[test]
    fn rejects_unpublished_and_invalid_releases() {
        for item in [
            Release {
                draft: true,
                ..release("v1.2.3")
            },
            Release {
                prerelease: true,
                ..release("v1.2.3")
            },
            release("v1.2.3-rc.1"),
            release("unreleased"),
            release("v1.0.2/other"),
        ] {
            assert!(compare(item, "0.0.5").is_err());
        }
    }

    #[tokio::test]
    async fn checks_only_release_metadata_and_handles_api_errors() {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use serde_json::json;
        let app = Router::new()
            .route(
                "/latest",
                get(|headers: axum::http::HeaderMap| async move {
                    assert!(!headers.contains_key("authorization"));
                    assert_eq!(headers["accept"], "application/vnd.github+json");
                    assert!(headers["user-agent"]
                        .to_str()
                        .unwrap()
                        .starts_with("Freehand-Rust/"));
                    Json(
                        json!({"tag_name":"v0.0.10","prerelease":false,"draft":false,
                    "html_url":"https://example.invalid/ignored"}),
                    )
                }),
            )
            .route("/limited", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route("/invalid", get(|| async { "not a release" }))
            .route("/oversize", get(|| async { "x".repeat(1024 * 1024 + 1) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = latest(&format!("{base}/latest")).await.unwrap();
        let result = compare(response, "0.0.5").unwrap();
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({"status":"available","latest":"0.0.10"})
        );
        for path in ["missing", "limited", "invalid", "oversize"] {
            assert!(latest(&format!("{base}/{path}")).await.is_err());
        }
        server.abort();
    }
}
