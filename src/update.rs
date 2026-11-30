//! Update check: compares the latest GitHub release with this version and installs its MSI.

use eframe::egui;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use ureq::ResponseExt;

const REPO: &str = "https://github.com/thomas3577/notepad";

#[derive(Clone, Default)]
pub enum Status {
    #[default]
    UpToDate,
    Available(String),
    Downloading,
    /// Version and error.
    Failed(String, String),
}

#[derive(Clone)]
pub struct Updater {
    status: Arc<Mutex<Status>>,
    ctx: egui::Context,
}

impl Updater {
    /// Checks for a newer release in the background, hourly until one is found; the
    /// status bar shows the result.
    pub fn start(ctx: egui::Context) -> Self {
        let u = Updater { status: Default::default(), ctx };
        let bg = u.clone();
        std::thread::spawn(move || {
            loop {
                // a release is published before its MSI is built and attached
                if let Some(v) = latest().filter(|v| newer(v, env!("CARGO_PKG_VERSION")) && msi_exists(v)) {
                    bg.set(Status::Available(v));
                    return;
                }
                std::thread::sleep(std::time::Duration::from_secs(60 * 60));
            }
        });
        u
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn set(&self, s: Status) {
        *self.status.lock().unwrap() = s;
        self.ctx.request_repaint();
    }

    /// Downloads the MSI, starts it and closes Notepad (the session keeps all tabs);
    /// Notepad starts again when the installer is done.
    pub fn install(&self, version: String) {
        self.set(Status::Downloading);
        let bg = self.clone();
        std::thread::spawn(move || match run_installer(&version) {
            Ok(()) => {
                bg.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                bg.ctx.request_repaint();
            }
            Err(e) => bg.set(Status::Failed(version, e)),
        });
    }
}

/// Version of the latest release: /releases/latest redirects to /releases/tag/v1.2.3.
fn latest() -> Option<String> {
    let response = ureq::head(format!("{REPO}/releases/latest")).call().ok()?;
    tag_version(&response.get_uri().to_string())
}

fn msi_exists(version: &str) -> bool {
    ureq::head(msi_url(version)).call().is_ok()
}

/// Asset name as built by .github/workflows/release.yml.
fn msi_url(version: &str) -> String {
    format!("{REPO}/releases/download/v{version}/notepad-{version}-x64.msi")
}

fn tag_version(url: &str) -> Option<String> {
    Some(url.rsplit_once("/tag/")?.1.trim().trim_start_matches('v').to_string())
}

fn newer(latest: &str, current: &str) -> bool {
    let parse = |v: &str| v.split('.').map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    parse(latest) > parse(current)
}

/// Downloads the MSI and starts it; RELAUNCH=1 makes the installer start Notepad when done.
fn run_installer(version: &str) -> Result<(), String> {
    let msi = std::env::temp_dir().join(format!("notepad-{version}-x64.msi"));
    let url = msi_url(version);
    download(&url, &msi).map_err(|e| format!("Download failed: {url}: {e}"))?;
    // msiexec from System32, never from the working directory (which may be Downloads)
    let system32 = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into())).join("System32");
    Command::new(system32.join("msiexec.exe"))
        .current_dir(&system32)
        .arg("/i")
        .arg(&msi)
        .args(["/passive", "RELAUNCH=1"])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn download(url: &str, path: &std::path::Path) -> Result<(), String> {
    let mut response = ureq::get(url).call().map_err(|e| e.to_string())?;
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    std::io::copy(&mut response.body_mut().as_reader(), &mut file).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("0.7.10", "0.7.2"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.7.2", "0.7.2"));
        assert!(!newer("0.7.1", "0.7.2"));
        assert!(!newer("garbage", "0.7.2"));
        assert_eq!(tag_version("https://github.com/thomas3577/notepad/releases/tag/v0.7.3").as_deref(), Some("0.7.3"));
        assert_eq!(tag_version("https://github.com/thomas3577/notepad/releases"), None);
    }
}
