//! Install only the package selected by the native Release client for this running bundle.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

pub(super) fn supported(app: &tauri::AppHandle) -> bool {
    platform::supported(app)
}

pub(super) fn install(
    app: &tauri::AppHandle,
    path: &std::path::Path,
    version: &str,
) -> Result<(), String> {
    platform::install(app, path, version)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub(super) fn supported(_: &tauri::AppHandle) -> bool {
        false
    }
    pub(super) fn install(
        _: &tauri::AppHandle,
        _: &std::path::Path,
        _: &str,
    ) -> Result<(), String> {
        Err("当前平台不支持自动安装".into())
    }
}
