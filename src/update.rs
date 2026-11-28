//! Checking for new versions on GitHub Releases, and `disql update`.
//!
//! - On startup, DisQL quietly asks GitHub whether there's a newer release and prints a
//!   one-line note if so. It never changes anything by itself.
//!   Turn the check off with `check_updates = false` in disql.toml or `DISQL_NO_UPDATE_CHECK=1`.
//! - `disql update` downloads the right file for this computer, checks it against the
//!   release's `SHA256SUMS.txt`, and replaces the running program with it.

use crate::error::{DisqlError, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{io::Read, time::Duration};

const REPO: &str = "StacikM/disql";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub html_url: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

impl Release {
    pub fn version(&self) -> &str {
        self.tag_name.trim_start_matches('v')
    }
}

fn err(e: impl std::fmt::Display) -> DisqlError {
    DisqlError::Command(format!("update: {e}"))
}

/// A network error with its underlying cause (like "certificate not trusted"), which reqwest hides otherwise.
fn net_err(e: reqwest::Error) -> DisqlError {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text.push_str(": ");
        text.push_str(&s.to_string());
        source = s.source();
    }
    err(text)
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("disql/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .map_err(err)
}

/// `1.2.3` → (1, 2, 3). Anything after a `-` (like `-beta`) is ignored.
fn parse(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches('v');
    let v = v.split(['-', '+']).next()?;
    let mut parts = v.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
        parts.next().flatten().unwrap_or(0),
    ))
}

/// Whether `latest` is newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse(latest), parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// The newest published release.
pub async fn latest_release(timeout: Duration) -> Result<Release> {
    let resp = client(timeout)?
        .get(format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(err(format!("GitHub answered {}", resp.status())));
    }
    let bytes = resp.bytes().await.map_err(err)?;
    serde_json::from_slice(&bytes).map_err(err)
}

/// The startup check: a short message if there's a newer version, `None` otherwise
/// (including when GitHub can't be reached; it never gets in the way).
pub async fn check_quietly() -> Option<String> {
    let release = latest_release(Duration::from_secs(4)).await.ok()?;
    is_newer(release.version(), CURRENT).then(|| {
        format!(
            "DisQL {} is out (you have {CURRENT}). Run `disql update` to get it.",
            release.tag_name
        )
    })
}

/// The release file name part for this computer, like `linux-x64`.
pub fn platform() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x64",
        ("macos", "aarch64") => "macos-arm64",
        ("macos", "x86_64") => "macos-x64",
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        _ => return None,
    })
}

async fn download(url: &str) -> Result<Vec<u8>> {
    let resp = client(Duration::from_secs(300))?
        .get(url)
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(err(format!("downloading {url}: {}", resp.status())));
    }
    Ok(resp.bytes().await.map_err(err)?.to_vec())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Takes the `disql` program out of a release archive.
fn extract(archive_name: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let exe = if cfg!(windows) { "disql.exe" } else { "disql" };
    let is_exe = |path: &str| path.rsplit(['/', '\\']).next() == Some(exe);
    if archive_name.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(err)?;
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).map_err(err)?;
            let name = file.name().map_err(err)?.into_owned();
            if is_exe(&name) {
                let mut out = Vec::new();
                file.read_to_end(&mut out).map_err(err)?;
                return Ok(out);
            }
        }
    } else {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        for entry in tar.entries().map_err(err)? {
            let mut entry = entry.map_err(err)?;
            let path = entry.path().map_err(err)?.to_string_lossy().into_owned();
            if is_exe(&path) {
                let mut out = Vec::new();
                entry.read_to_end(&mut out).map_err(err)?;
                return Ok(out);
            }
        }
    }
    Err(err(format!("{archive_name} doesn't contain {exe}")))
}

/// Downloads a release for this computer, checks it, and returns the new program.
pub async fn fetch_program(release: &Release) -> Result<Vec<u8>> {
    let platform = platform().ok_or_else(|| {
        err(format!(
            "there's no download for {} {}. Build it from source instead",
            std::env::consts::OS,
            std::env::consts::ARCH
        ))
    })?;
    let suffix = format!("-{platform}.");
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.contains(&suffix))
        .ok_or_else(|| {
            err(format!(
                "{} has no download for {platform}",
                release.tag_name
            ))
        })?;

    println!("Downloading {}...", asset.name);
    let archive = download(&asset.browser_download_url).await?;

    // Check the download against the checksums published with the release.
    match release.assets.iter().find(|a| a.name == "SHA256SUMS.txt") {
        Some(sums) => {
            let sums =
                String::from_utf8_lossy(&download(&sums.browser_download_url).await?).into_owned();
            let expected = sums
                .lines()
                .find_map(|l| {
                    let (hash, name) = l.split_once(char::is_whitespace)?;
                    (name.trim().trim_start_matches('*') == asset.name).then(|| hash.to_lowercase())
                })
                .ok_or_else(|| err(format!("SHA256SUMS.txt doesn't list {}", asset.name)))?;
            if sha256_hex(&archive) != expected {
                return Err(err(
                    "the download is damaged (checksum doesn't match). Nothing was changed; try again",
                ));
            }
            println!("Checksum OK.");
        }
        None => println!("(This release has no checksums, so the download wasn't checked.)"),
    }
    extract(&asset.name, &archive)
}

/// Replaces the running program with `program`.
pub fn install(program: &[u8]) -> Result<()> {
    let exe = std::env::current_exe().map_err(err)?;
    let tmp = exe.with_extension("new");
    std::fs::write(&tmp, program)
        .map_err(|e| err(format!("can't write next to {}: {e}", exe.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(err)?;
    }
    let result = self_replace::self_replace(&tmp);
    let _ = std::fs::remove_file(&tmp);
    result.map_err(|e| {
        err(format!(
            "couldn't replace {}: {e}. If it's in a system folder, run the update with sudo/as administrator",
            exe.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
        assert!(is_newer("v0.2.0-beta", "0.1.0"));
    }

    #[test]
    fn extracts_from_tar_gz() {
        let mut tar_bytes = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::fast());
            let mut builder = tar::Builder::new(gz);
            for (name, data) in [
                ("disql-v9/README.md", &b"readme"[..]),
                ("disql-v9/disql", b"PROGRAM"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, name, data).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        if !cfg!(windows) {
            assert_eq!(extract("x.tar.gz", &tar_bytes).unwrap(), b"PROGRAM");
        }
    }
}
