use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use tauri::{
    AppHandle, Manager,
    utils::{
        config::{BundleType, NSISInstallerMode},
        platform::bundle_type,
    },
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
    },
    UI::{
        Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

pub(super) fn supported(app: &AppHandle) -> bool {
    managed_install(app).is_some()
}

fn managed_install(app: &AppHandle) -> Option<()> {
    let config = app.config();
    if !matches!(bundle_type(), Some(BundleType::Nsis))
        || config.bundle.windows.nsis.as_ref()?.install_mode != NSISInstallerMode::CurrentUser
    {
        return None;
    }

    let product = config.product_name.as_deref()?;
    let manufacturer = config.bundle.publisher.as_deref().unwrap_or_else(|| {
        config
            .identifier
            .split('.')
            .nth(1)
            .unwrap_or(&config.identifier)
    });
    let install_key = format!(r"Software\{manufacturer}\{product}");
    let uninstall_key = format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{product}");

    // Check the same saved path the NSIS installer will restore, not just the
    // patched bundle marker (which a portable copy of the executable retains).
    let location = PathBuf::from(registry_string(&install_key, "")?);
    if !location.is_absolute() {
        return None;
    }
    let location = location.canonicalize().ok()?;
    let registered = quoted_registry_path(&uninstall_key, "InstallLocation")?;
    if registered.canonicalize().ok()? != location {
        return None;
    }
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let exe_name = registry_string(&uninstall_key, "MainBinaryName")?;
    if exe.parent()? != location.as_path() || exe.file_name()? != exe_name.as_os_str() {
        return None;
    }
    let uninstaller = quoted_registry_path(&uninstall_key, "UninstallString")?;
    let expected = location.join("uninstall.exe");
    if !expected.is_file() || uninstaller.canonicalize().ok()? != expected {
        return None;
    }
    Some(())
}

fn registry_string(key: &str, name: &str) -> Option<OsString> {
    let key: Vec<u16> = key.encode_utf16().chain([0]).collect();
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut bytes = 0u32;
    let value = |data, bytes| {
        // SAFETY: names are NUL-terminated; on the second call the buffer has
        // at least the supplied byte capacity.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                data,
                bytes,
            )
        }
    };
    if value(null_mut(), &mut bytes) != ERROR_SUCCESS || !(2..=65_536).contains(&bytes) {
        return None;
    }
    let mut data = vec![0u16; (bytes as usize).div_ceil(2)];
    if value(data.as_mut_ptr().cast(), &mut bytes) != ERROR_SUCCESS || bytes % 2 != 0 {
        return None;
    }
    let contents = data.get(..bytes as usize / 2)?.strip_suffix(&[0])?;
    (!contents.contains(&0)).then(|| OsString::from_wide(contents))
}

fn quoted_registry_path(key: &str, name: &str) -> Option<PathBuf> {
    let value: Vec<u16> = registry_string(key, name)?.encode_wide().collect();
    let path = PathBuf::from(OsString::from_wide(
        value
            .strip_prefix(&[b'"' as u16])?
            .strip_suffix(&[b'"' as u16])?,
    ));
    path.is_absolute().then_some(path)
}

pub(super) fn install(app: &AppHandle, package: &Path, version: &str) -> Result<(), String> {
    if !supported(app) {
        return Err("当前程序不是受管的 NSIS 安装，无法自动更新".into());
    }
    let directory = package
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or("更新安装程序缺少有效的本地路径")?;
    let file = path_argument(package.as_os_str())?;
    let directory = path_argument(directory.as_os_str())?;
    // These options are handled by the pinned Tauri NSIS template. In update
    // mode our installer waits for the old executable to be released itself.
    let parameters: Vec<u16> = "/P /UPDATE /R".encode_utf16().chain([0]).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        hwnd: app
            .get_webview_window("main")
            .and_then(|window| window.hwnd().ok())
            .map_or(null_mut(), |hwnd| hwnd.0),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        lpDirectory: directory.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };

    let _com = ComApartment::initialize()?;
    // SAFETY: the input UTF-16 strings and the writable struct live for the
    // duration of the synchronous Shell call. The default verb uses the
    // installer manifest and Windows' normal elevation and security prompts.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            Err("已取消启动更新安装程序".into())
        } else {
            Err(format!("无法启动 {version} 的更新安装程序：{error}"))
        };
    }
    if info.hProcess.is_null() {
        return Err("Windows 未确认启动更新安装程序".into());
    }
    // SAFETY: ShellExecuteExW returned an owned process handle. Releasing it
    // neither terminates nor waits for the installer.
    unsafe { CloseHandle(info.hProcess) };
    Ok(())
}

fn path_argument(value: &OsStr) -> Result<Vec<u16>, String> {
    let mut value: Vec<_> = value.encode_wide().collect();
    if value.contains(&0) {
        return Err("更新安装程序路径无效".into());
    }
    value.push(0);
    Ok(value)
}

struct ComApartment;

impl ComApartment {
    fn initialize() -> Result<Self, String> {
        // SAFETY: COM is initialized for this worker thread only, and the
        // guard balances every successful call (including S_FALSE).
        let status = unsafe {
            CoInitializeEx(
                null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if status < 0 {
            return Err(format!(
                "无法初始化 Windows 更新安装程序（0x{:08X}）",
                status as u32
            ));
        }
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: the guard is scoped to the same thread that initialized COM.
        unsafe { CoUninitialize() };
    }
}
