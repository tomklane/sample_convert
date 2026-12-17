//! In-app updates from GitHub Releases.
//!
//! 1. `check` asks the GitHub API for the latest release and compares its tag with this build.
//! 2. `download` fetches this platform's zip, checking its size and SHA-256 digest.
//! 3. `install` puts the new version in place:
//!    - macOS: the whole `Sample Convert.app` bundle is swapped, so its code signature stays valid.
//!    - Windows: the running .exe is renamed aside (Windows allows that) and the new one put in its place.
//!    - Linux: the binary is atomically replaced.
//! 4. `relaunch` starts the new version; the caller then quits.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const REPO: &str = "tomklane/sample_convert";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Release asset for this platform (must match .github/workflows/build.yml).
pub fn asset_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Sample-Convert-macOS.zip"
    } else if cfg!(target_os = "windows") {
        "Sample-Convert-Windows.zip"
    } else {
        "Sample-Convert-Linux.zip"
    }
}

fn api_url() -> String {
    // Overridable so the whole update path can be tested against a local server.
    std::env::var("SAMPLE_CONVERT_UPDATE_URL")
        .unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"))
}

pub fn releases_page() -> String {
    format!("https://github.com/{REPO}/releases/latest")
}

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub page: String,
    pub asset: Option<Asset>,
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    /// "sha256:…", provided by GitHub for release assets.
    #[serde(default)]
    digest: Option<String>,
}

/// `v1.2.3` / `1.2.3-beta` → (1, 2, 3)
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let core = v.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u64>());
    let a = it.next()?.ok()?;
    let b = it.next().unwrap_or(Ok(0)).ok()?;
    let c = it.next().unwrap_or(Ok(0)).ok()?;
    Some((a, b, c))
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .user_agent(&format!("sample_convert/{CURRENT_VERSION}"))
        .try_proxy_from_env(true)
        .build()
}

/// Parses a GitHub "latest release" response. Returns `None` if it isn't newer than this build.
pub fn parse_release(json: &str, current: &str) -> Result<Option<Release>> {
    let r: GhRelease = serde_json::from_str(json).context("unexpected reply from GitHub")?;
    if r.draft || r.prerelease || !is_newer(&r.tag_name, current) {
        return Ok(None);
    }
    let asset = r
        .assets
        .into_iter()
        .find(|a| a.name == asset_name())
        .map(|a| Asset {
            name: a.name,
            url: a.browser_download_url,
            size: a.size,
            sha256: a
                .digest
                .and_then(|d| d.strip_prefix("sha256:").map(|s| s.to_ascii_lowercase())),
        });
    Ok(Some(Release {
        version: r.tag_name.trim_start_matches(['v', 'V']).to_string(),
        notes: r.body.unwrap_or_default().replace("\r\n", "\n"),
        page: r.html_url.unwrap_or_else(releases_page),
        asset,
    }))
}

/// Checks GitHub for a newer release.
pub fn check() -> Result<Option<Release>> {
    let resp = agent()
        .get(&api_url())
        .set("Accept", "application/vnd.github+json")
        .call();
    let body = match resp {
        Ok(r) => r.into_string()?,
        // No releases published yet.
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(ureq::Error::Status(403, _)) => {
            bail!("GitHub is rate-limiting update checks; try again later")
        }
        Err(ureq::Error::Status(code, _)) => bail!("GitHub returned HTTP {code}"),
        Err(e) => bail!("couldn't reach GitHub ({e})"),
    };
    parse_release(&body, CURRENT_VERSION)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Downloads the asset to a temporary file, verifying size and SHA-256.
pub fn download(
    asset: &Asset,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    let resp = agent()
        .get(&asset.url)
        .call()
        .map_err(|e| anyhow!("download failed ({e})"))?;
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(asset.size);
    let dest = std::env::temp_dir().join(format!("sample_convert_update_{}", asset.name));
    let mut out = File::create(&dest)?;
    let mut reader = resp.into_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            let _ = fs::remove_file(&dest);
            bail!("cancelled");
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        got += n as u64;
        if total > 0 {
            progress((got as f64 / total as f64).min(1.0) as f32);
        }
    }
    out.flush()?;
    drop(out);
    if asset.size > 0 && got != asset.size {
        let _ = fs::remove_file(&dest);
        bail!("download was incomplete ({got} of {} bytes)", asset.size);
    }
    if let Some(want) = &asset.sha256 {
        let have = hex(&hasher.finalize());
        if &have != want {
            let _ = fs::remove_file(&dest);
            bail!("download is corrupt (checksum mismatch)");
        }
    }
    Ok(dest)
}

/// Extracts a zip safely (no paths outside `dest`), keeping Unix permissions.
fn extract_zip(zip_path: &Path, dest: &Path) -> Result<()> {
    let mut z =
        zip::ZipArchive::new(File::open(zip_path)?).context("update file isn't a valid zip")?;
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        let Some(rel) = f.enclosed_name() else {
            continue;
        };
        if rel
            .components()
            .next()
            .map(|c| c.as_os_str() == "__MACOSX")
            .unwrap_or(false)
        {
            continue;
        }
        let path = dest.join(rel);
        if f.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        #[cfg(unix)]
        let mode = f.unix_mode();
        #[cfg(unix)]
        if let Some(m) = mode {
            // Symlinks (macOS frameworks use them).
            if m & 0o170000 == 0o120000 {
                let mut target = String::new();
                f.read_to_string(&mut target)?;
                let _ = fs::remove_file(&path);
                std::os::unix::fs::symlink(target, &path)?;
                continue;
            }
        }
        let mut out = File::create(&path)?;
        std::io::copy(&mut f, &mut out)?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(m & 0o7777))?;
        }
    }
    Ok(())
}

/// The installed thing to replace: the `.app` bundle on macOS, otherwise the executable.
pub fn install_target() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    if cfg!(target_os = "macos") {
        if exe.to_string_lossy().contains("/AppTranslocation/") {
            bail!(
                "macOS is running the app from a temporary location. Move Sample Convert to \
                 your Applications folder, open it from there, then update."
            );
        }
        // …/Sample Convert.app/Contents/MacOS/sample_convert
        if let Some(bundle) = exe.parent().and_then(Path::parent).and_then(Path::parent) {
            if bundle.extension().map(|e| e == "app").unwrap_or(false) {
                return Ok(bundle.to_path_buf());
            }
        }
    }
    Ok(exe)
}

fn find_payload(dir: &Path, want_app: bool) -> Result<PathBuf> {
    let mut best: Option<(u64, PathBuf)> = None;
    for e in walkdir::WalkDir::new(dir)
        .max_depth(3)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let p = e.path();
        if want_app {
            if e.file_type().is_dir() && p.extension().map(|x| x == "app").unwrap_or(false) {
                return Ok(p.to_path_buf());
            }
        } else if e.file_type().is_file() {
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let exe_like = if cfg!(windows) {
                name.ends_with(".exe")
            } else {
                name.starts_with("sample")
            };
            if exe_like {
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                if best.as_ref().map(|(l, _)| len > *l).unwrap_or(true) {
                    best = Some((len, p.to_path_buf()));
                }
            }
        }
    }
    best.map(|(_, p)| p)
        .ok_or_else(|| anyhow!("the update doesn't contain the app"))
}

/// Installs the downloaded zip over this app. Returns the path to launch.
pub fn install(zip_path: &Path) -> Result<PathBuf> {
    install_into(zip_path, &install_target()?)
}

/// Installs the zip over `target` (a `.app` bundle or an executable).
pub fn install_into(zip_path: &Path, target: &Path) -> Result<PathBuf> {
    let target = target.to_path_buf();
    let parent = target
        .parent()
        .ok_or_else(|| anyhow!("can't find the app's folder"))?;
    // Unpack next to the app so the final move is a rename on the same disk.
    let staging = parent.join(format!(".sample_convert_update_{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| {
        anyhow!(
            "can't write to {} ({e}). Download the new version from the releases page instead.",
            parent.display()
        )
    })?;
    let result = (|| -> Result<PathBuf> {
        extract_zip(zip_path, &staging)?;
        let is_bundle = target.extension().map(|e| e == "app").unwrap_or(false);
        let payload = find_payload(&staging, is_bundle)?;
        let old = parent.join(format!(
            ".{}.old",
            target.file_name().unwrap_or_default().to_string_lossy()
        ));
        if old.is_dir() {
            fs::remove_dir_all(&old).ok();
        } else {
            fs::remove_file(&old).ok();
        }
        // Move the current version aside, put the new one in its place.
        fs::rename(&target, &old).with_context(|| format!("can't replace {}", target.display()))?;
        if let Err(e) = fs::rename(&payload, &target) {
            let _ = fs::rename(&old, &target); // roll back
            return Err(anyhow!("couldn't install the update: {e}"));
        }
        #[cfg(unix)]
        if !is_bundle {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        }
        // Unix lets us delete the old version while it runs; Windows cleans up next launch.
        if !cfg!(windows) {
            if old.is_dir() {
                fs::remove_dir_all(&old).ok();
            } else {
                fs::remove_file(&old).ok();
            }
        }
        Ok(target.clone())
    })();
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_file(zip_path);
    result
}

/// Starts the newly installed version.
pub fn relaunch(target: &Path) -> Result<()> {
    if target.extension().map(|e| e == "app").unwrap_or(false) {
        std::process::Command::new("open")
            .arg("-n")
            .arg(target)
            .spawn()?;
    } else {
        std::process::Command::new(target).spawn()?;
    }
    Ok(())
}

/// Removes what a previous update left behind (Windows can't delete a running .exe).
pub fn cleanup_old() {
    if let Ok(target) = install_target() {
        if let (Some(parent), Some(name)) = (target.parent(), target.file_name()) {
            let old = parent.join(format!(".{}.old", name.to_string_lossy()));
            if old.is_dir() {
                let _ = fs::remove_dir_all(&old);
            } else if old.exists() {
                let _ = fs::remove_file(&old);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Preferences
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Check for a new version when the app opens.
    pub auto_check: bool,
    /// A version the user chose to skip.
    pub skipped_version: Option<String>,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            auto_check: true,
            skipped_version: None,
        }
    }
}

fn prefs_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("Sample Convert")
            .join("prefs.json"),
    )
}

impl Prefs {
    pub fn load() -> Prefs {
        prefs_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Some(p) = prefs_path() {
            if let Some(d) = p.parent() {
                let _ = fs::create_dir_all(d);
            }
            if let Ok(s) = serde_json::to_string_pretty(self) {
                let _ = fs::write(p, s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("v0.1.10", "0.1.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.0.9", "0.1.0"));
        assert!(!is_newer("nightly", "0.1.0"));
        assert_eq!(parse_version("v2.3"), Some((2, 3, 0)));
        assert_eq!(parse_version("1.2.3-beta.1"), Some((1, 2, 3)));
    }

    #[test]
    fn parses_github_release() {
        let json = format!(
            r#"{{"tag_name":"v0.9.0","html_url":"https://github.com/x/y/releases/tag/v0.9.0",
               "draft":false,"prerelease":false,"body":"Fixes\r\n- one",
               "assets":[{{"name":"other.zip","browser_download_url":"https://e/o","size":1}},
                         {{"name":"{}","browser_download_url":"https://e/a","size":1234,
                           "digest":"sha256:ABCDEF"}}]}}"#,
            asset_name()
        );
        let r = parse_release(&json, "0.1.0").unwrap().unwrap();
        assert_eq!(r.version, "0.9.0");
        assert_eq!(r.notes, "Fixes\n- one");
        let a = r.asset.unwrap();
        assert_eq!((a.url.as_str(), a.size), ("https://e/a", 1234));
        assert_eq!(a.sha256.as_deref(), Some("abcdef"));
        assert!(parse_release(&json, "0.9.0").unwrap().is_none());
        let pre = json.replace(r#""prerelease":false"#, r#""prerelease":true"#);
        assert!(parse_release(&pre, "0.1.0").unwrap().is_none());
    }
}
