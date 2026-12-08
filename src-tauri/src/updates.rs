//! Desktop handoff: the webview can request a version, never an executable path or URL.
use crate::{
    mcp::Controller,
    release_update::{self, Asset, Package},
    state::Backend,
    update_install,
};
use serde::Serialize;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, Manager, State,
    ipc::Channel,
    utils::{config::BundleType, platform::bundle_type},
};
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit};

const BUSY: &str = "已有更新操作进行中，请稍后再试";

#[derive(Default)]
pub struct Updates {
    candidate: Arc<Mutex<Option<Candidate>>>,
    phase: SyncMutex<InstallPhase>,
}

#[derive(Default)]
enum InstallPhase {
    #[default]
    Idle,
    Installing,
    // Do not admit a new operation between handing off the installation and the OS exit event.
    Exiting {
        _usb: OwnedMutexGuard<()>,
        _jobs: OwnedMutexGuard<()>,
        _dialogs: OwnedSemaphorePermit,
    },
}

impl Updates {
    pub fn blocks_close(&self) -> bool {
        matches!(*self.phase.lock().unwrap(), InstallPhase::Installing)
    }
}

struct Installation<'a>(&'a Updates);

impl Drop for Installation<'_> {
    fn drop(&mut self) {
        let mut phase = self.0.phase.lock().unwrap();
        if matches!(*phase, InstallPhase::Installing) {
            *phase = InstallPhase::Idle;
        }
    }
}

struct Candidate {
    asset: Asset,
    downloaded: Option<PathBuf>,
}

impl Candidate {
    fn for_version<'a>(slot: &'a mut Option<Self>, version: &str) -> Result<&'a mut Self, String> {
        slot.as_mut()
            .filter(|c| c.asset.version == version)
            .ok_or_else(|| "待更新版本已变化，请重新检查更新".into())
    }

    fn reveal_only(&self) -> bool {
        self.asset.filename.ends_with(".AppImage")
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    version: String,
    filename: String,
    reveal_only: bool,
    can_install: bool,
}

#[derive(Serialize)]
pub struct Progress {
    downloaded: u64,
    total: u64,
}

#[tauri::command]
pub async fn check_app_update(
    app: AppHandle,
    updates: State<'_, Updates>,
) -> Result<Option<UpdateInfo>, String> {
    let mut slot = updates.candidate.try_lock().map_err(|_| BUSY)?;
    *slot = None;
    let package = if matches!(bundle_type(), Some(BundleType::Deb)) {
        Package::Debian
    } else {
        Package::Gui
    };
    let Some(asset) = release_update::check(package).await? else {
        return Ok(None);
    };
    let candidate = Candidate {
        asset,
        downloaded: None,
    };
    let info = UpdateInfo {
        version: candidate.asset.version.clone(),
        filename: candidate.asset.filename.clone(),
        reveal_only: candidate.reveal_only(),
        can_install: tokio::task::spawn_blocking(move || update_install::supported(&app))
            .await
            .map_err(|e| format!("无法识别当前安装方式：{e}"))?,
    };
    *slot = Some(candidate);
    Ok(Some(info))
}

#[tauri::command]
pub async fn download_app_update(
    app: AppHandle,
    version: String,
    on_progress: Channel<Progress>,
    updates: State<'_, Updates>,
) -> Result<String, String> {
    let mut slot = updates.candidate.try_lock().map_err(|_| BUSY)?;
    let candidate = Candidate::for_version(&mut slot, &version)?;
    candidate.downloaded = None;
    let directory = app
        .path()
        .download_dir()
        .map_err(|e| format!("无法定位下载目录：{e}"))?;
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| format!("无法创建下载目录：{e}"))?;
    let mut last = Instant::now();
    let path = release_update::download(&candidate.asset, &directory, |downloaded, total| {
        if last.elapsed() >= Duration::from_millis(150) || downloaded == total {
            let _ = on_progress.send(Progress { downloaded, total });
            last = Instant::now();
        }
    })
    .await?;
    let display = path.display().to_string();
    candidate.downloaded = Some(path);
    Ok(display)
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallResult {
    Busy,
    Started,
}

#[tauri::command]
pub async fn install_app_update(
    app: AppHandle,
    version: String,
    updates: State<'_, Updates>,
) -> Result<InstallResult, String> {
    let mut slot = updates
        .candidate
        .clone()
        .try_lock_owned()
        .map_err(|_| BUSY)?;
    tokio::task::spawn_blocking(move || {
        let candidate = Candidate::for_version(&mut slot, &version)?;
        let source = candidate
            .downloaded
            .as_ref()
            .ok_or("请先下载并校验更新包")?;
        let updates = app.state::<Updates>();
        let backend = app.state::<Arc<Backend>>();
        let controller = app.state::<Controller>();
        let Ok(usb) = backend.usb_gate.clone().try_lock_owned() else {
            return Ok(InstallResult::Busy);
        };
        let Ok(jobs) = backend.job_admission.clone().try_lock_owned() else {
            return Ok(InstallResult::Busy);
        };
        if backend.is_busy() {
            return Ok(InstallResult::Busy);
        }
        let Some(dialogs) = controller.dialogs.reserve_for_update()? else {
            return Ok(InstallResult::Busy);
        };
        {
            let mut phase = updates.phase.lock().unwrap();
            if !matches!(*phase, InstallPhase::Idle) {
                return Err(BUSY.into());
            }
            *phase = InstallPhase::Installing;
        }
        let _installation = Installation(&updates);
        let mut root = app
            .path()
            .app_cache_dir()
            .map_err(|e| format!("无法定位更新缓存：{e}"))?;
        root.push("update-install");
        #[cfg(windows)]
        root.push(&version);
        std::fs::create_dir_all(&root).map_err(|e| format!("无法创建更新缓存：{e}"))?;
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let stage = builder
            .prefix("stage-")
            .tempdir_in(&root)
            .map_err(|e| format!("无法创建安装暂存目录：{e}"))?;
        let (package, verified) =
            release_update::stage_for_install(&candidate.asset, source, stage.path())?;
        update_install::install(&app, &package, &version)?;
        drop(verified);
        // NSIS still needs the EXE after we exit. The upgraded application cleans it up.
        #[cfg(windows)]
        let _ = stage.keep();
        #[cfg(not(windows))]
        drop(stage);
        tauri::async_runtime::block_on(controller.stop_for_restart());
        *updates.phase.lock().unwrap() = InstallPhase::Exiting {
            _usb: usb,
            _jobs: jobs,
            _dialogs: dialogs,
        };
        #[cfg(windows)]
        app.exit(0); // NSIS /R is responsible for launching the installed version.
        #[cfg(not(windows))]
        app.request_restart();
        Ok(InstallResult::Started)
    })
    .await
    .map_err(|e| format!("安装更新失败：{e}"))?
}

#[cfg(windows)]
pub fn clean_installed_stages(app: &AppHandle) {
    // Do not touch stages for a newer release (another process may still be installing it).
    let Ok(current) = semver::Version::parse(env!("CARGO_PKG_VERSION")) else {
        return;
    };
    let Ok(cache) = app.path().app_cache_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(cache.join("update-install")) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|ty| ty.is_dir())
            && semver::Version::parse(&entry.file_name().to_string_lossy())
                .is_ok_and(|v| !v.cmp_precedence(&current).is_gt())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[tauri::command]
pub async fn open_app_update(
    version: String,
    updates: State<'_, Updates>,
    backend: State<'_, Arc<Backend>>,
) -> Result<(), String> {
    let mut slot = updates
        .candidate
        .clone()
        .try_lock_owned()
        .map_err(|_| BUSY)?;
    let backend = backend.inner().clone();
    tokio::task::spawn_blocking(move || {
        let candidate = Candidate::for_version(&mut slot, &version)?;
        let path = candidate
            .downloaded
            .as_ref()
            .ok_or("请先下载并校验更新包")?;
        // Downloads is user-visible: the file may have been replaced since it was saved.
        let _verified_file = release_update::verify_file(&candidate.asset, path)?;
        let target = if candidate.reveal_only() {
            path.parent().ok_or("无法定位 AppImage 的下载目录")?
        } else {
            path.as_path()
        };
        // Local unpack jobs only use the active-job slot; USB queries only use usb_gate.
        // Hold both just for the OS handoff, not for the download or the external installer.
        let _usb = backend
            .usb_gate
            .try_lock()
            .map_err(|_| "设备正在操作或扫描，请稍后再打开更新包")?;
        let active = backend.active.lock().map_err(|_| "无法读取任务状态")?;
        if active.is_some() {
            return Err("任务进行中，请等待结束后再打开更新包".into());
        }
        open::that_detached(target).map_err(|e| format!("无法打开 {}：{e}", target.display()))
    })
    .await
    .map_err(|e| format!("打开更新包失败：{e}"))?
}

#[tauri::command]
pub fn open_app_releases() -> Result<(), String> {
    open::that_detached("https://github.com/FantasyGmm/rkdevtool-next/releases/latest")
        .map_err(|e| format!("无法打开 GitHub：{e}"))
}
