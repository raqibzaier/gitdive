use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tauri::{Emitter, Manager};
use tokio::io::AsyncWriteExt;

const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/raqibzaier/gitdive/releases/latest";
const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60; // 6 hours
const INITIAL_DELAY_SECS: u64 = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_notes: String,
    pub download_url: String,
    pub asset_name: String,
    pub html_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub percent: Option<u8>,
}

pub struct UpdaterState {
    pub pending: Mutex<Option<UpdateInfo>>,
    pub skipped_version: Mutex<Option<String>>,
}

impl Default for UpdaterState {
    fn default() -> Self {
        Self {
            pending: Mutex::new(None),
            skipped_version: Mutex::new(None),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    body: Option<String>,
    html_url: String,
    assets: Vec<GitHubAsset>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

pub fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

fn select_windows_asset(assets: &[GitHubAsset]) -> Option<&GitHubAsset> {
    assets
        .iter()
        .find(|a| a.name.to_lowercase().ends_with("-setup.exe"))
        .or_else(|| assets.iter().find(|a| a.name.to_lowercase().ends_with(".exe")))
        .or_else(|| assets.iter().find(|a| a.name.to_lowercase().ends_with(".msi")))
}

pub async fn check_for_update() -> Result<Option<UpdateInfo>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

    let resp = client
        .get(GITHUB_LATEST_RELEASE_URL)
        .header("User-Agent", "GitDive-Updater/1.0")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub API returned status {}", resp.status()));
    }

    let release: GitHubRelease = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse GitHub release JSON: {e}"))?;

    if release.draft || release.prerelease {
        return Ok(None);
    }

    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let latest_version = release.tag_name.trim_start_matches(['v', 'V']).to_string();

    if !is_newer_version(&current_version, &latest_version) {
        return Ok(None);
    }

    let Some(asset) = select_windows_asset(&release.assets) else {
        return Ok(None);
    };

    Ok(Some(UpdateInfo {
        current_version,
        latest_version,
        release_notes: release.body.unwrap_or_default(),
        download_url: asset.browser_download_url.clone(),
        asset_name: asset.name.clone(),
        html_url: release.html_url,
    }))
}

fn show_updater_window(app: &tauri::AppHandle, info: &UpdateInfo) {
    if let Some(win) = app.get_webview_window("updater") {
        let _ = win.emit("update-available", info);
        let _ = win.center();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

pub fn start_background_updater(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(INITIAL_DELAY_SECS)).await;

        loop {
            match check_for_update().await {
                Ok(Some(info)) => {
                    let is_skipped = {
                        let state = app.state::<UpdaterState>();
                        let skipped = state
                            .skipped_version
                            .lock()
                            .ok()
                            .and_then(|g| g.clone());
                        skipped.as_deref() == Some(info.latest_version.as_str())
                    };

                    if !is_skipped {
                        if let Ok(mut pending) = app.state::<UpdaterState>().pending.lock() {
                            *pending = Some(info.clone());
                        }
                        show_updater_window(&app, &info);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!("GitDive updater check skipped: {err}");
                }
            }

            tokio::time::sleep(std::time::Duration::from_secs(CHECK_INTERVAL_SECS)).await;
        }
    });
}

#[tauri::command]
pub async fn check_for_update_now(
    app: tauri::AppHandle,
    state: tauri::State<'_, UpdaterState>,
) -> Result<Option<UpdateInfo>, String> {
    let info = check_for_update().await?;
    if let Some(ref update) = info {
        if let Ok(mut pending) = state.pending.lock() {
            *pending = Some(update.clone());
        }
        show_updater_window(&app, update);
    }
    Ok(info)
}

#[tauri::command]
pub fn get_pending_update(state: tauri::State<'_, UpdaterState>) -> Option<UpdateInfo> {
    state.pending.lock().ok().and_then(|g| g.clone())
}

#[tauri::command]
pub fn dismiss_update_window(
    app: tauri::AppHandle,
    skip_version: Option<String>,
    state: tauri::State<'_, UpdaterState>,
) {
    if let Some(ver) = skip_version {
        if let Ok(mut skipped) = state.skipped_version.lock() {
            *skipped = Some(ver);
        }
    }
    if let Some(win) = app.get_webview_window("updater") {
        let _ = win.hide();
    }
}

#[tauri::command]
pub async fn install_update(
    app: tauri::AppHandle,
    state: tauri::State<'_, UpdaterState>,
) -> Result<(), String> {
    let info = state
        .pending
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "No pending update available".to_string())?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| format!("Failed to build download client: {e}"))?;

    let resp = client
        .get(&info.download_url)
        .header("User-Agent", "GitDive-Updater/1.0")
        .send()
        .await
        .map_err(|e| format!("Download failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Download returned HTTP {}", resp.status()));
    }

    let total = resp.content_length();
    let temp_path = std::env::temp_dir().join(format!("GitDive_update_{}", info.asset_name));

    let mut file = tokio::fs::File::create(&temp_path)
        .await
        .map_err(|e| format!("Failed to create temp installer: {e}"))?;

    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_percent: Option<u8> = None;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Download stream error: {e}"))?;
        file.write_all(&bytes)
            .await
            .map_err(|e| format!("Failed to write installer: {e}"))?;
        downloaded += bytes.len() as u64;

        let percent = total.map(|t| {
            if t == 0 {
                100
            } else {
                ((downloaded as f64 / t as f64) * 100.0).min(100.0) as u8
            }
        });

        if percent != last_percent || percent.is_none() {
            last_percent = percent;
            if let Some(win) = app.get_webview_window("updater") {
                let _ = win.emit(
                    "update-download-progress",
                    DownloadProgress {
                        downloaded,
                        total,
                        percent,
                    },
                );
            }
        }
    }

    file.flush()
        .await
        .map_err(|e| format!("Failed to flush installer: {e}"))?;
    drop(file);

    let launch_res = if temp_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("msi"))
        .unwrap_or(false)
    {
        std::process::Command::new("msiexec")
            .arg("/i")
            .arg(&temp_path)
            .spawn()
    } else {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            let escaped = temp_path.to_string_lossy().replace('\'', "''");
            let ps_script = format!(
                "Start-Sleep -Seconds 1; \
                 Start-Process -FilePath '{}' -ArgumentList '/S' -Wait; \
                 $exe = Join-Path $env:LOCALAPPDATA 'GitDive\\gitdive.exe'; \
                 if (Test-Path $exe) {{ Start-Process -FilePath $exe }}",
                escaped
            );
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::process::Command::new(&temp_path).spawn()
        }
    };

    launch_res.map_err(|e| format!("Failed to launch installer: {e}"))?;

    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_semver() {
        assert_eq!(parse_semver("1.0.0"), Some((1, 0, 0)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("V2.0.1-beta.1"), Some((2, 0, 1)));
        assert_eq!(parse_semver("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_semver("invalid"), None);
    }

    #[test]
    fn test_is_newer_version() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("1.0.0", "v1.1.0"));
        assert!(is_newer_version("1.0.0", "2.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.1.0", "1.0.9"));
        assert!(!is_newer_version("1.0.0", "invalid"));
    }
}
