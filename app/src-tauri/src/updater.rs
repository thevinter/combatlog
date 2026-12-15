//! Optional self-update from the GitHub releases of thevinter/combatlog.
//!
//! The UI calls `check` (at most a few times a day, and only if the user
//! hasn't turned update checks off) and, when the user clicks the banner,
//! `install`. Nothing is downloaded without that click.
//!
//! Install strategy per platform, matching what `.github/workflows/app.yml`
//! attaches to each release:
//! - Windows: the NSIS `*-setup.exe` in passive mode (`/P /UPDATE /R`, the
//!   same flags tauri-plugin-updater uses), or the `.msi` via msiexec if the
//!   app was installed from the MSI.
//! - Linux AppImage: the running AppImage file is replaced in place and
//!   relaunched.
//! - Anything else (deb/rpm, other arches): no self-install; the UI just
//!   opens the release page.
//!
//! The asset URL is never taken from the frontend: `check` stores the asset it
//! found and `install` only ever installs that one. If GitHub reports a
//! SHA-256 digest for the asset, the download is verified against it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/thevinter/combatlog/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/thevinter/combatlog/releases/download/";
const USER_AGENT: &str = concat!("combatlog/", env!("CARGO_PKG_VERSION"));

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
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
    /// e.g. "sha256:ab12..." (GitHub fills this in for newer uploads).
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    /// Release page, shown when we can't (or fail to) self-install.
    pub notes_url: String,
    /// `false` means this install type can't self-update; the UI should send
    /// the user to `notes_url` instead.
    pub can_install: bool,
}

#[derive(Clone, Debug)]
struct PendingAsset {
    name: String,
    url: String,
    size: u64,
    sha256: Option<String>,
}

static PENDING: Mutex<Option<PendingAsset>> = Mutex::new(None);
static INSTALLING: AtomicBool = AtomicBool::new(false);

fn client() -> Result<wreq::Client> {
    // wreq follows no redirects by default; release downloads redirect to
    // GitHub's asset CDN.
    Ok(wreq::Client::builder()
        .redirect(wreq::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

/// "v0.4.10" -> [0, 4, 10]. Pre-release/build suffixes are ignored.
fn parse_version(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

fn is_newer(latest: &str, current: &str) -> bool {
    let (mut a, mut b) = (parse_version(latest), parse_version(current));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a > b
}

/// Picks the release asset this particular install can update itself from.
fn pick_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    let find = |suffix: &str| assets.iter().find(|a| a.name.ends_with(suffix));
    if !cfg!(target_arch = "x86_64") {
        // CI only builds x86_64 bundles.
        return None;
    }
    #[cfg(windows)]
    {
        if installed_from_msi() {
            find(".msi")
        } else {
            find("-setup.exe").or_else(|| find(".msi"))
        }
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_some() {
            find(".AppImage")
        } else {
            None // deb/rpm: leave it to the package manager / release page
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = find;
        None
    }
}

/// NSIS installs per-user under %LOCALAPPDATA%; the MSI installs per-machine
/// (Program Files). Use the exe location to tell which one we came from.
#[cfg(windows)]
fn installed_from_msi() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return false };
    !exe.starts_with(PathBuf::from(local))
}

/// Returns `Some` when a newer release than the running app exists.
pub async fn check() -> Result<Option<UpdateInfo>> {
    let resp = client()?
        .get(LATEST_RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .context("contacting GitHub")?;
    if resp.status().as_u16() == 404 {
        return Ok(None); // no published release yet
    }
    let release: GhRelease = resp
        .error_for_status()
        .context("GitHub releases API")?
        .json()
        .await
        .context("parsing GitHub release")?;

    let current = env!("CARGO_PKG_VERSION");
    if release.draft || release.prerelease || !is_newer(&release.tag_name, current) {
        *PENDING.lock().unwrap() = None;
        return Ok(None);
    }

    let asset = pick_asset(&release.assets)
        .filter(|a| a.browser_download_url.starts_with(DOWNLOAD_PREFIX))
        .map(|a| PendingAsset {
            name: a.name.clone(),
            url: a.browser_download_url.clone(),
            size: a.size,
            sha256: a
                .digest
                .as_deref()
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(str::to_ascii_lowercase),
        });
    let can_install = asset.is_some();
    *PENDING.lock().unwrap() = asset;

    Ok(Some(UpdateInfo {
        current: current.to_string(),
        latest: release.tag_name.trim_start_matches(['v', 'V']).to_string(),
        notes_url: release.html_url,
        can_install,
    }))
}

/// Downloads and launches the update found by the last `check`, then exits
/// the app so the installer can replace it. Emits `update:progress`.
pub async fn install(app: &AppHandle) -> Result<()> {
    let asset = PENDING
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| anyhow!("no update available to install"))?;
    if INSTALLING.swap(true, Ordering::SeqCst) {
        bail!("an update is already being installed");
    }
    let result = install_inner(app, &asset).await;
    if result.is_err() {
        INSTALLING.store(false, Ordering::SeqCst);
    }
    result
}

async fn install_inner(app: &AppHandle, asset: &PendingAsset) -> Result<()> {
    #[cfg(windows)]
    {
        let dir = std::env::temp_dir().join("combatlog-update");
        let dest = dir.join(&asset.name);
        download(app, asset, &dest).await?;
        launch_windows_installer(&dest)?;
        app.exit(0);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let target = PathBuf::from(
            std::env::var_os("APPIMAGE").ok_or_else(|| anyhow!("not running as an AppImage"))?,
        );
        // Download next to the AppImage so the final rename is atomic.
        let staging = PathBuf::from(format!("{}.update", target.display()));
        download(app, asset, &staging).await?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
                .context("marking the new AppImage executable")?;
        }
        std::fs::rename(&staging, &target).with_context(|| {
            let _ = std::fs::remove_file(&staging);
            format!("replacing {}", target.display())
        })?;
        std::process::Command::new(&target)
            .spawn()
            .context("starting the updated AppImage")?;
        app.exit(0);
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (app, asset);
        bail!("self-update is not supported on this platform")
    }
}

#[cfg(windows)]
fn launch_windows_installer(path: &Path) -> Result<()> {
    use std::process::Command;
    let is_msi = path
        .extension()
        .map(|e| e.eq_ignore_ascii_case("msi"))
        .unwrap_or(false);
    let spawned = if is_msi {
        // msiexec asks for elevation itself when the install is per-machine.
        Command::new("msiexec")
            .arg("/i")
            .arg(path)
            .args(["/passive", "/promptrestart", "AUTOLAUNCHAPP=True"])
            .spawn()
    } else {
        // Passive: progress bar only, no wizard; /R relaunches the app after.
        Command::new(path).args(["/P", "/UPDATE", "/R"]).spawn()
    };
    spawned
        .map(|_| ())
        .with_context(|| format!("starting installer {}", path.display()))
}

async fn download(app: &AppHandle, asset: &PendingAsset, dest: &Path) -> Result<()> {
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut resp = client()?
        .get(&asset.url)
        .header("Accept", "application/octet-stream")
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("downloading update")?
        .error_for_status()
        .context("downloading update")?;
    let total = resp.content_length().unwrap_or(asset.size);

    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("creating {}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut done: u64 = 0;
    let mut last_pct = u64::MAX;
    let res: Result<()> = async {
        while let Some(chunk) = resp.chunk().await.context("downloading update")? {
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            done += chunk.len() as u64;
            let pct = if total > 0 { (done * 100 / total).min(100) } else { 0 };
            if pct != last_pct {
                last_pct = pct;
                let _ = app.emit(
                    "update:progress",
                    json!({ "downloaded": done, "total": total, "pct": pct }),
                );
            }
        }
        file.flush().await?;
        if asset.size > 0 && done != asset.size {
            bail!("download incomplete ({done} of {} bytes)", asset.size);
        }
        if let Some(expected) = &asset.sha256 {
            let got: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            if &got != expected {
                bail!("checksum mismatch for {}", asset.name);
            }
        }
        Ok(())
    }
    .await;
    drop(file);
    if res.is_err() {
        let _ = tokio::fs::remove_file(dest).await;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("v0.4.6", "0.4.5"));
        assert!(is_newer("0.5.0", "0.4.10"));
        assert!(is_newer("v0.4.10", "0.4.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("v0.4.5", "0.4.5"));
        assert!(!is_newer("0.4.5.0", "0.4.5"));
        assert!(!is_newer("v0.4.4", "0.4.5"));
        assert!(!is_newer("garbage", "0.4.5"));
    }
}
