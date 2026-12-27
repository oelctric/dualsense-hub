//! Looks for a newer release on GitHub, and fetches and starts its installer.
//! Nothing about you or your PC is sent; it only asks what the newest version is.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;
use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};

pub const REPO: &str = "oelctric/dualsense-hub";
pub const ASSET: &str = "DualSenseHub-Setup.exe";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Unknown,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release),
    Failed(String),
}

fn number(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.trim().trim_start_matches('v').split('.').map(str::parse);
    let found = [parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?];
    parts.next().is_none().then_some(found)
}

fn newer(found: &str, than: &str) -> bool {
    matches!((number(found), number(than)), (Some(a), Some(b)) if a > b)
}

/// Read GitHub's answer. Only an installer from our own releases, with a
/// checksum to verify it by, is ever offered.
fn parse(answer: &Value, current: &str) -> Result<Option<Release>, String> {
    let tag = answer["tag_name"].as_str().unwrap_or_default();
    if answer["draft"] == true || answer["prerelease"] == true || !newer(tag, current) {
        return Ok(None);
    }
    let asset = answer["assets"].as_array().into_iter().flatten().find(|a| a["name"] == ASSET);
    let Some(asset) = asset else { return Ok(None) };
    let url = asset["browser_download_url"].as_str().unwrap_or_default();
    if !url.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return Err("the download is not from this app's releases".into());
    }
    let sha256 = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).unwrap_or_default();
    if sha256.len() != 64 {
        return Err("the release has no checksum".into());
    }
    let version = tag.trim_start_matches('v').to_string();
    Ok(Some(Release { version, url: url.to_string(), sha256: sha256.to_lowercase() }))
}

/// Windows ships curl; use that copy and no other.
fn curl(arguments: &[&str]) -> Result<Vec<u8>, String> {
    let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let out = Command::new(format!(r"{windows}\System32\curl.exe"))
        .args(["--silent", "--show-error", "--fail", "--location", "--proto", "=https", "--user-agent", "DualSenseHub"])
        .args(arguments)
        .creation_flags(0x0800_0000) // no console window
        .output()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// The newer release, if there is one.
pub fn check() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    match curl(&["--max-time", "30", &url]) {
        Ok(body) => parse(&serde_json::from_slice(&body).map_err(|e| e.to_string())?, CURRENT),
        Err(e) if e.ends_with("404") => Ok(None), // nothing released yet
        Err(e) => Err(e),
    }
}

fn sha256(data: &[u8]) -> String {
    let mut digest = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut digest) };
    if status.is_err() {
        return String::new();
    }
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Download the installer and check it is exactly what the release published.
pub fn download(release: &Release) -> Result<PathBuf, String> {
    let folder = std::env::temp_dir().join(format!("DualSenseHub-{}", release.version));
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let file = folder.join(ASSET);
    curl(&["--max-time", "600", "--output", &file.to_string_lossy(), &release.url])?;
    let data = std::fs::read(&file).map_err(|e| e.to_string())?;
    if sha256(&data) != release.sha256 {
        let _ = std::fs::remove_file(&file);
        return Err("the download did not match its checksum".into());
    }
    Ok(file)
}

/// Hand over to the new installer, which closes us, swaps the program and reopens it.
pub fn install(installer: &PathBuf) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    Command::new(installer).arg("--update").arg(me).spawn().map(drop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer(tag: &str, url: &str, digest: &str) -> Value {
        json!({"tag_name": tag, "assets": [{"name": ASSET, "browser_download_url": url, "digest": digest}]})
    }

    #[test]
    fn offers_only_newer_and_trustworthy_releases() {
        let good = format!("https://github.com/{REPO}/releases/download/v1.2.0/{ASSET}");
        let digest = format!("sha256:{}", "ab".repeat(32));
        let found = parse(&answer("v1.2.0", &good, &digest), "1.0.0").unwrap().unwrap();
        assert_eq!(found.version, "1.2.0");
        assert_eq!(parse(&answer("v1.0.0", &good, &digest), "1.0.0"), Ok(None));
        assert_eq!(parse(&answer("v0.9.9", &good, &digest), "1.0.0"), Ok(None));
        assert!(newer("v1.10.0", "1.9.0") && !newer("junk", "1.0.0"));
        assert!(parse(&answer("v2.0.0", "https://example.com/x.exe", &digest), "1.0.0").is_err());
        assert!(parse(&answer("v2.0.0", &good, ""), "1.0.0").is_err());
    }

    #[test]
    fn checksum_matches_the_published_form() {
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
