//! Updates from the GitHub releases of reteren/Rebuffer.
//!
//! The newest release is read from the GitHub API. A release is offered only
//! when its tag is a higher version than this build, it is neither a draft nor
//! a pre-release, and it carries `Rebuffer_<version>_x64-setup.exe` with the
//! SHA-256 GitHub computed for it (the asset's `digest`). The download must
//! come from this repository's release URLs on github.com, match that size
//! and that hash; anything else is refused. There is no code signature, so
//! trust ends where trust in the GitHub releases ends.
//!
//! Nothing here runs the installer or decides when to look: the app does.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::Agent;

use crate::error::{AppError, AppResult};

const LATEST: &str = "https://api.github.com/repos/reteren/Rebuffer/releases/latest";
/// Where a release's own files are served from. An asset URL elsewhere is not
/// ours, whatever the API says.
const DOWNLOAD_PREFIX: &str = "https://github.com/reteren/Rebuffer/releases/download/";
/// The API reply is a few kilobytes; release notes are the bulk of it.
const METADATA_LIMIT: u64 = 1024 * 1024;
/// The installer is about 7 MB; a far larger asset is not one.
const INSTALLER_LIMIT: u64 = 200 * 1024 * 1024;

/// A newer release, ready to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// `1.3.9`, without a leading `v`.
    pub version: String,
    /// The release text as written on GitHub.
    pub notes: String,
    /// The release page, for a browser.
    pub page: String,
    pub asset_name: String,
    pub asset_url: String,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// Asks GitHub for the newest release. `Ok(None)`: nothing newer than
/// `current` (or nothing that qualifies as an update).
pub fn check(current: &str) -> AppResult<Option<Release>> {
    let body = agent(Duration::from_secs(30))
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(net)?
        .body_mut()
        .with_config()
        .limit(METADATA_LIMIT)
        .read_to_string()
        .map_err(net)?;
    parse(&body, current)
}

/// The update `body` (a GitHub API release) offers over `current`, if any.
fn parse(body: &str, current: &str) -> AppResult<Option<Release>> {
    let r: ApiRelease = serde_json::from_str(body)?;
    if r.draft || r.prerelease {
        return Ok(None);
    }
    let version = r.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    if !is_newer(&version, current) {
        return Ok(None);
    }
    let name = format!("Rebuffer_{version}_x64-setup.exe");
    let Some(asset) = r.assets.into_iter().find(|a| a.name == name) else {
        tracing::warn!("release {version} has no {name}");
        return Ok(None);
    };
    if !asset.browser_download_url.starts_with(DOWNLOAD_PREFIX) {
        tracing::warn!(
            "release {version}: {} is not a release URL of this repository",
            asset.browser_download_url
        );
        return Ok(None);
    }
    let Some(sha256) = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
    else {
        tracing::warn!("release {version}: {name} has no SHA-256 digest");
        return Ok(None);
    };
    if asset.size == 0 || asset.size > INSTALLER_LIMIT {
        return Ok(None);
    }
    Ok(Some(Release {
        version,
        notes: r.body.unwrap_or_default().trim().to_string(),
        page: r.html_url,
        asset_name: name,
        asset_url: asset.browser_download_url,
        size: asset.size,
        sha256,
    }))
}

/// Whether `candidate` is a higher `major.minor.patch` than `current`.
/// Anything that does not read as one is never newer.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (numbers(candidate), numbers(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn numbers(v: &str) -> Option<[u64; 3]> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let mut parts = v.split('.');
    let mut out = [0u64; 3];
    for slot in &mut out {
        *slot = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Downloads the installer into `dir` and checks its size and SHA-256.
/// `progress(done, total)` is called as bytes arrive. Returns the verified
/// file; a file that fails a check is deleted.
pub fn download(
    release: &Release,
    dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> AppResult<PathBuf> {
    fs::create_dir_all(dir)?;
    let target = dir.join(&release.asset_name);
    let partial = dir.join(format!("{}.part", release.asset_name));

    let result = (|| -> AppResult<()> {
        let mut response = agent(Duration::from_secs(600))
            .get(&release.asset_url)
            .call()
            .map_err(net)?;
        let mut reader = response
            .body_mut()
            .with_config()
            .limit(INSTALLER_LIMIT)
            .reader();
        let mut file = fs::File::create(&partial)?;
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])?;
            done += n as u64;
            if done > release.size {
                return Err(AppError::Net(
                    "the download is larger than announced".into(),
                ));
            }
            progress(done, release.size);
        }
        file.sync_all()?;
        if done != release.size {
            return Err(AppError::Net(format!(
                "the download stopped at {done} of {} bytes",
                release.size
            )));
        }
        let hash = hex(&hasher.finalize());
        if hash != release.sha256 {
            return Err(AppError::Net(format!(
                "checksum mismatch: got {hash}, expected {}",
                release.sha256
            )));
        }
        Ok(())
    })();

    if let Err(e) = result {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    // A file left from an earlier attempt is replaced by the checked one.
    let _ = fs::remove_file(&target);
    fs::rename(&partial, &target)?;
    Ok(target)
}

/// Removes installers downloaded earlier. Called once the running build is
/// the one they installed, or newer.
pub fn clear(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn agent(total: Duration) -> Agent {
    Agent::config_builder()
        .timeout_global(Some(total))
        .timeout_connect(Some(Duration::from_secs(15)))
        .user_agent("Rebuffer-updater")
        .tls_config(
            TlsConfig::builder()
                // As in preview.rs: Schannel, trusting what Windows trusts.
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into()
}

fn net(e: ureq::Error) -> AppError {
    AppError::Net(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json(tag: &str, asset: &str, url: &str, digest: Option<&str>) -> String {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/reteren/Rebuffer/releases/tag/1.3.9",
            "body": "Fixes.\n",
            "assets": [{
                "name": asset,
                "browser_download_url": url,
                "size": 6954375,
                "digest": digest,
            }]
        })
        .to_string()
    }

    const URL: &str =
        "https://github.com/reteren/Rebuffer/releases/download/1.3.9/Rebuffer_1.3.9_x64-setup.exe";
    const DIGEST: &str = "sha256:FD773C1CE3E9C6531337232828A134732BDE2D2E6AD2B4D62BBF5A70C0443518";

    #[test]
    fn versions_compare_by_number() {
        assert!(is_newer("1.3.9", "1.3.8"));
        assert!(is_newer("1.10.0", "1.9.9"));
        assert!(is_newer("v2.0.0", "1.99.99"));
        assert!(!is_newer("1.3.8", "1.3.8"));
        assert!(!is_newer("1.3.7", "1.3.8"));
        assert!(!is_newer("1.3", "1.2.0"));
        assert!(!is_newer("1.3.9-beta", "1.3.8"));
        assert!(!is_newer("latest", "1.3.8"));
    }

    #[test]
    fn a_newer_release_is_offered_with_its_checksum() {
        let json = release_json("1.3.9", "Rebuffer_1.3.9_x64-setup.exe", URL, Some(DIGEST));
        let r = parse(&json, "1.3.8").unwrap().expect("offered");
        assert_eq!(r.version, "1.3.9");
        assert_eq!(r.size, 6954375);
        assert_eq!(
            r.sha256,
            "fd773c1ce3e9c6531337232828a134732bde2d2e6ad2b4d62bbf5a70c0443518"
        );
        assert_eq!(r.notes, "Fixes.");
        let json = release_json("v1.3.9", "Rebuffer_1.3.9_x64-setup.exe", URL, Some(DIGEST));
        assert!(parse(&json, "1.3.8").unwrap().is_some());
    }

    #[test]
    fn the_same_or_an_older_release_is_not_offered() {
        let json = release_json("1.3.9", "Rebuffer_1.3.9_x64-setup.exe", URL, Some(DIGEST));
        assert_eq!(parse(&json, "1.3.9").unwrap(), None);
        assert_eq!(parse(&json, "1.4.0").unwrap(), None);
    }

    #[test]
    fn a_release_without_a_checkable_installer_is_not_offered() {
        // No digest.
        let json = release_json("1.3.9", "Rebuffer_1.3.9_x64-setup.exe", URL, None);
        assert_eq!(parse(&json, "1.3.8").unwrap(), None);
        // A file of another name.
        let json = release_json("1.3.9", "setup.exe", URL, Some(DIGEST));
        assert_eq!(parse(&json, "1.3.8").unwrap(), None);
        // Served from somewhere else.
        let elsewhere = "https://example.com/Rebuffer_1.3.9_x64-setup.exe";
        let json = release_json(
            "1.3.9",
            "Rebuffer_1.3.9_x64-setup.exe",
            elsewhere,
            Some(DIGEST),
        );
        assert_eq!(parse(&json, "1.3.8").unwrap(), None);
        // Another repository's release.
        let fork = "https://github.com/someone/Rebuffer/releases/download/1.3.9/Rebuffer_1.3.9_x64-setup.exe";
        let json = release_json("1.3.9", "Rebuffer_1.3.9_x64-setup.exe", fork, Some(DIGEST));
        assert_eq!(parse(&json, "1.3.8").unwrap(), None);
    }

    #[test]
    fn drafts_and_prereleases_are_skipped() {
        let mut v: serde_json::Value = serde_json::from_str(&release_json(
            "1.3.9",
            "Rebuffer_1.3.9_x64-setup.exe",
            URL,
            Some(DIGEST),
        ))
        .unwrap();
        v["prerelease"] = true.into();
        assert_eq!(parse(&v.to_string(), "1.3.8").unwrap(), None);
    }

    /// Leaves the machine: `cargo test -- --ignored the_real_latest_release`.
    #[test]
    #[ignore]
    fn the_real_latest_release_reads() {
        // 0.0.1 is older than anything published, so the newest qualifies.
        let r = check("0.0.1").unwrap().expect("a release");
        assert!(r.asset_url.starts_with(DOWNLOAD_PREFIX));
    }
}
