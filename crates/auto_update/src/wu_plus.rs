use anyhow::{Context as _, Result};
use http_client::http::{StatusCode, header::RETRY_AFTER};
use http_client::{HttpClient, HttpClientWithUrl};
use release_channel::WuPlusVersion;
use serde::Deserialize;
use smol::io::AsyncReadExt;

#[derive(Debug)]
pub(super) struct ReleaseAsset {
    pub(super) version: WuPlusVersion,
    pub(super) url: String,
    pub(super) digest: String,
}

const WU_PLUS_RELEASES_API_URL: &str = "https://api.github.com/repos/chenqinru/wu-plus/releases";
const WU_PLUS_RELEASES_URL: &str = "https://github.com/chenqinru/wu-plus/releases";
const WU_PLUS_TAG_PREFIX: &str = "wu-plus-v";

pub(super) fn release_page(version: WuPlusVersion) -> String {
    format!("{WU_PLUS_RELEASES_URL}/tag/{WU_PLUS_TAG_PREFIX}{version}")
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

pub(super) fn github_asset_name(asset: &str, os: &str, arch: &str) -> Result<String> {
    match (asset, os) {
        ("zed", "macos") => Ok(format!("Wu-Plus-{arch}.dmg")),
        ("zed", "linux") => Ok(format!("wu-plus-linux-{arch}.tar.gz")),
        ("zed", "windows") => Ok(format!("Wu-Plus-{arch}.exe")),
        ("wu-remote-server", _) => Ok(format!("wu-remote-server-{os}-{arch}.gz")),
        _ => anyhow::bail!("no release asset for {asset} on {os}"),
    }
}

async fn read_release_metadata(client: &HttpClientWithUrl, url: &str) -> Result<String> {
    const MAX_METADATA_BYTES: u64 = 64 * 1024;

    let mut response = client.get(url, Default::default(), true).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "failed to fetch release metadata from {url}: {}",
        response.status()
    );
    let mut metadata = String::new();
    response
        .body_mut()
        .take(MAX_METADATA_BYTES + 1)
        .read_to_string(&mut metadata)
        .await?;
    anyhow::ensure!(
        metadata.len() as u64 <= MAX_METADATA_BYTES,
        "release metadata is too large: {url}"
    );
    Ok(metadata)
}

async fn get_release_asset_from_checksums(
    client: &HttpClientWithUrl,
    version: Option<WuPlusVersion>,
    asset_name: &str,
) -> Result<ReleaseAsset> {
    let version = match version {
        Some(version) => version,
        None => {
            let url = format!("{WU_PLUS_RELEASES_URL}/latest/download/version.txt");
            read_release_metadata(client, &url)
                .await?
                .trim()
                .parse()
                .context("invalid Wu Plus release version in version.txt")?
        }
    };
    // Pin both the checksum and the download so a new release cannot change one independently.
    let release_url = format!("{WU_PLUS_RELEASES_URL}/download/{WU_PLUS_TAG_PREFIX}{version}");
    let checksums = read_release_metadata(client, &format!("{release_url}/SHA256SUMS")).await?;
    let mut matches = checksums.lines().filter_map(|line| {
        let (digest, name) = line.split_once([' ', '\t'])?;
        let name = name.trim_start().trim_start_matches('*');
        (name == asset_name).then_some(digest)
    });
    let digest = matches
        .next()
        .with_context(|| format!("release {version} has no checksum for {asset_name}"))?;
    anyhow::ensure!(
        is_sha256(digest) && matches.next().is_none(),
        "release {version} has an invalid checksum for {asset_name}"
    );
    Ok(ReleaseAsset {
        version,
        url: format!("{release_url}/{asset_name}"),
        digest: digest.to_owned(),
    })
}

fn is_sha256(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) async fn get_release_asset(
    http_client: &HttpClientWithUrl,
    version: Option<WuPlusVersion>,
    asset: &str,
    os: &str,
    arch: &str,
) -> Result<ReleaseAsset> {
    let asset_name = github_asset_name(asset, os, arch)?;
    let url = match version {
        Some(version) => {
            format!("{WU_PLUS_RELEASES_API_URL}/tags/{WU_PLUS_TAG_PREFIX}{version}")
        }
        None => format!("{WU_PLUS_RELEASES_API_URL}/latest"),
    };

    let mut response = http_client
        .get(url.as_str(), Default::default(), true)
        .await?;
    let status = response.status();
    let rate_limit_headers = response.headers().contains_key(RETRY_AFTER)
        || response
            .headers()
            .get("x-ratelimit-remaining")
            .is_some_and(|remaining| remaining == "0");
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;

    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (rate_limit_headers
                || String::from_utf8_lossy(&body)
                    .to_ascii_lowercase()
                    .contains("rate limit")))
    {
        log::info!("GitHub release API rate limited; checking published release metadata");
        return get_release_asset_from_checksums(http_client, version, &asset_name)
            .await
            .context("GitHub release API rate limited and release metadata fallback failed");
    }

    anyhow::ensure!(
        status.is_success(),
        "failed to fetch release: {:?}",
        String::from_utf8_lossy(&body),
    );

    let release: GitHubRelease = serde_json::from_slice(body.as_slice()).with_context(|| {
        format!(
            "error deserializing release {:?}",
            String::from_utf8_lossy(&body),
        )
    })?;

    let asset = release
        .assets
        .into_iter()
        .find(|release_asset| release_asset.name == asset_name)
        .with_context(|| {
            format!(
                "release {} has no asset named {asset_name}",
                release.tag_name
            )
        })?;

    let release_version = release
        .tag_name
        .strip_prefix(WU_PLUS_TAG_PREFIX)
        .with_context(|| format!("unexpected release tag {}", release.tag_name))?
        .parse()
        .with_context(|| format!("invalid release version in tag {}", release.tag_name))?;
    anyhow::ensure!(
        version.is_none_or(|requested| requested == release_version),
        "unexpected release version {release_version}"
    );
    let Some(digest) = asset.digest else {
        return get_release_asset_from_checksums(http_client, Some(release_version), &asset_name)
            .await
            .context(
                "GitHub release asset has no digest and its published checksum could not be loaded",
            );
    };
    let digest = digest.strip_prefix("sha256:").unwrap_or(&digest);
    anyhow::ensure!(
        is_sha256(digest),
        "release {release_version} has an invalid digest for {asset_name}"
    );
    Ok(ReleaseAsset {
        version: release_version,
        url: asset.browser_download_url,
        digest: digest.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use http_client::{FakeHttpClient, Response};

    use super::*;

    #[gpui::test]
    async fn missing_api_digest_requires_a_checksum_for_the_selected_release() {
        let client = FakeHttpClient::create(|request| async move {
            let body = match request.uri().path() {
                "/repos/chenqinru/wu-plus/releases/latest" => serde_json::json!({
                    "tag_name": "wu-plus-v1.6.0.2",
                    "assets": [{
                        "name": "Wu-Plus-aarch64.dmg",
                        "browser_download_url": "https://example.com/unverified",
                    }],
                })
                .to_string(),
                "/chenqinru/wu-plus/releases/download/wu-plus-v1.6.0.2/SHA256SUMS" => {
                    format!("{}  Wu-Plus-x86_64.dmg\n", "0".repeat(64))
                }
                path => anyhow::bail!("unexpected request to {path}"),
            };
            Ok(Response::new(body.into()))
        });

        let error = get_release_asset(&client, None, "zed", "macos", "aarch64")
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("release 1.6.0.2 has no checksum for Wu-Plus-aarch64.dmg")
        );
    }
}
