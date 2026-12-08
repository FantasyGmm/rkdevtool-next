use std::{
    ffi::{CString, OsStr},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Read, Seek},
    mem::MaybeUninit,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};
use tauri::{
    AppHandle, Manager,
    utils::{config::BundleType, platform::bundle_type},
};

const UNSUPPORTED: &str = "当前 Linux 安装不支持自动更新，请手动安装下载的更新包";
// Tauri bundles the Cargo binary in /usr/bin and kebab-cases the product name for dpkg.
const DEB_BINARY: &str = "/usr/bin/rkdevtool-next";
const DEB_NAME: &str = "rk-dev-tool-next";
const DPKG: &str = "/usr/bin/dpkg";
const DPKG_DEB: &str = "/usr/bin/dpkg-deb";
const DPKG_QUERY: &str = "/usr/bin/dpkg-query";
const PKEXEC: &str = "/usr/bin/pkexec";

pub(super) fn supported(app: &AppHandle) -> bool {
    if !unprivileged() {
        return false;
    }
    match bundle_type() {
        Some(BundleType::AppImage) => appimage_target(app).is_ok(),
        Some(BundleType::Deb) => debian_source(app).is_ok(),
        _ => false,
    }
}

pub(super) fn install(app: &AppHandle, package: &Path, version: &str) -> Result<(), String> {
    if !unprivileged() {
        return Err("请以普通用户身份启动应用后再安装更新".into());
    }
    if !package.is_absolute() {
        return Err("无法定位已验证的 Linux 更新包".into());
    }
    match bundle_type() {
        Some(BundleType::AppImage) if package.extension() == Some(OsStr::new("AppImage")) => {
            install_appimage(app, package)
        }
        Some(BundleType::Deb) if package.extension() == Some(OsStr::new("deb")) => {
            install_debian(app, package, version)
        }
        _ => Err(UNSUPPORTED.into()),
    }
}

fn unprivileged() -> bool {
    // SAFETY: these libc queries have no preconditions.
    unsafe { libc::getuid() != 0 && libc::getuid() == libc::geteuid() }
}

fn accessible(path: &Path, mode: libc::c_int) -> bool {
    CString::new(path.as_os_str().as_bytes())
        // SAFETY: the path is a live, NUL-terminated C string.
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), mode) == 0 })
}

fn is_fuse_mount(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut info = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: path is NUL-terminated; a successful statfs initializes info.
    unsafe {
        libc::statfs(path.as_ptr(), info.as_mut_ptr()) == 0
            && info.assume_init().f_type == libc::FUSE_SUPER_MAGIC
    }
}

fn same_inode(left: &Metadata, right: &Metadata) -> bool {
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

fn open_appimage(path: &Path) -> io::Result<(File, Metadata)> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    let mut header = [0; 11];
    if !metadata.is_file()
        || file.read_exact(&mut header).is_err()
        || &header[..4] != b"\x7fELF"
        || &header[8..] != b"AI\x02"
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "不是 AppImage 文件",
        ));
    }
    Ok((file, metadata))
}

fn appimage_target(app: &AppHandle) -> Result<(PathBuf, Metadata), String> {
    let env = app.env();
    let target = env.appimage.map(PathBuf::from).ok_or(UNSUPPORTED)?;
    let mount = env.appdir.map(PathBuf::from).ok_or(UNSUPPORTED)?;
    let exe = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|_| UNSUPPORTED)?;
    let mount = mount.canonicalize().map_err(|_| UNSUPPORTED)?;
    if !target.is_absolute()
        || !mount
            .file_name()
            .is_some_and(|name| name.as_bytes().starts_with(b".mount_"))
        || !is_fuse_mount(&mount)
        || !exe.starts_with(&mount)
        || target.starts_with(&mount)
        || target.canonicalize().map_err(|_| UNSUPPORTED)? != target
    {
        return Err(UNSUPPORTED.into());
    }
    let (_, metadata) =
        open_appimage(&target).map_err(|e| format!("无法读取启动应用的 AppImage：{e}"))?;
    // SAFETY: geteuid has no preconditions. Never replace an image owned by someone else.
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7000 != 0
        || !accessible(&target, libc::X_OK)
        || !accessible(target.parent().ok_or(UNSUPPORTED)?, libc::W_OK | libc::X_OK)
    {
        return Err("启动应用的 AppImage 或所在目录不可自动替换，请手动更新".into());
    }
    Ok((target, metadata))
}

fn install_appimage(app: &AppHandle, package: &Path) -> Result<(), String> {
    let (target, original) = appimage_target(app)?;
    let (mut source, _) = open_appimage(package).map_err(|e| format!("无法读取更新包：{e}"))?;
    // The header check read from this handle; copy the complete file, including the header.
    source
        .rewind()
        .map_err(|e| format!("无法读取更新包：{e}"))?;
    let mut replacement = tempfile::Builder::new()
        .prefix(".rkdevtool-appimage-")
        .tempfile_in(target.parent().ok_or(UNSUPPORTED)?)
        .map_err(|e| format!("无法在 AppImage 所在目录创建更新文件：{e}"))?;
    io::copy(&mut source, replacement.as_file_mut())
        .and_then(|_| {
            replacement
                .as_file()
                .set_permissions(Permissions::from_mode(original.mode() & 0o777))
        })
        .and_then(|_| replacement.as_file().sync_all())
        .map_err(|e| format!("无法保存 AppImage 更新：{e}"))?;
    let current =
        fs::symlink_metadata(&target).map_err(|e| format!("无法检查启动应用的 AppImage：{e}"))?;
    if !same_inode(&original, &current) || !accessible(replacement.path(), libc::X_OK) {
        return Err("启动应用的 AppImage 已变化，或替换文件不可执行".into());
    }
    // Tauri restarts from the same absolute APPIMAGE path, not from the old mount.
    replacement
        .persist(&target)
        .map_err(|e| format!("无法替换启动应用的 AppImage：{}", e.error))?;
    Ok(())
}

fn query(command: &mut Command, context: &str) -> Result<String, String> {
    let output = command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("{context}：{e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{context}：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("{context}：{e}"))
}

fn installed_deb_version() -> Result<(String, String), String> {
    let output = query(
        Command::new(DPKG_QUERY).args([
            "--show",
            "--showformat=${Status}\n${Version}\n${Architecture}\n",
            "--",
            DEB_NAME,
        ]),
        "无法查询已安装的 Debian 软件包",
    )?;
    match output.lines().collect::<Vec<_>>().as_slice() {
        ["install ok installed", version, architecture] => {
            Ok((version.to_string(), architecture.to_string()))
        }
        _ => Err("Debian 软件包未正常安装，或已设为保留当前版本".into()),
    }
}

fn debian_source(app: &AppHandle) -> Result<String, String> {
    // Tauri would pick an inherited APPIMAGE over the installed Debian binary when restarting.
    if app.env().appimage.is_some() {
        return Err(UNSUPPORTED.into());
    }
    if ![DPKG, DPKG_DEB, DPKG_QUERY, PKEXEC]
        .iter()
        .all(|path| accessible(Path::new(path), libc::X_OK))
    {
        return Err("自动安装 Debian 更新需要 dpkg 和系统 Polkit 授权工具".into());
    }
    let running = fs::metadata("/proc/self/exe").map_err(|_| UNSUPPORTED)?;
    let installed = fs::symlink_metadata(DEB_BINARY).map_err(|_| UNSUPPORTED)?;
    if std::env::current_exe().map_err(|_| UNSUPPORTED)? != Path::new(DEB_BINARY)
        || !installed.is_file()
        || installed.uid() != 0
        || !same_inode(&installed, &running)
    {
        return Err(UNSUPPORTED.into());
    }
    let entries = query(
        Command::new(DPKG_QUERY).args(["--listfiles", "--", DEB_NAME]),
        "无法核实当前应用的 Debian 软件包来源",
    )?;
    let (version, architecture) = installed_deb_version()?;
    if !entries.lines().any(|path| path == DEB_BINARY)
        || version != app.package_info().version.to_string()
    {
        return Err(UNSUPPORTED.into());
    }
    Ok(architecture)
}

fn install_debian(app: &AppHandle, package: &Path, version: &str) -> Result<(), String> {
    let architecture = debian_source(app)?;
    let output = query(
        Command::new(DPKG_DEB)
            .args([
                "--show",
                "--showformat=${Package}\n${Version}\n${Architecture}\n",
                "--",
            ])
            .arg(package),
        "无法读取更新包的 Debian 元数据",
    )?;
    if !output.lines().eq([DEB_NAME, version, &architecture]) {
        return Err("更新包的 Debian 包名、版本或架构与当前应用不匹配".into());
    }

    // Only the verified local package is passed to the system installer. Do not use a shell,
    // an authentication agent in the terminal, or a package operation that can resolve other packages.
    let result = Command::new(PKEXEC)
        .args([
            "--disable-internal-agent",
            DPKG,
            "--refuse-downgrade",
            "--install",
            "--",
        ])
        .arg(package)
        .output()
        .map_err(|e| format!("无法启动系统 Debian 安装程序：{e}"))?;
    match result.status.code() {
        Some(0) => {}
        Some(126) => return Err("已取消 Debian 更新授权".into()),
        Some(127) => {
            return Err("未取得 Debian 更新授权，请确认桌面会话已启用 Polkit 授权代理".into());
        }
        _ => {
            return Err(format!(
                "Debian 安装失败：{}",
                String::from_utf8_lossy(&result.stderr).trim()
            ));
        }
    }
    let (installed_version, installed_architecture) = installed_deb_version()?;
    if installed_version != version || installed_architecture != architecture {
        return Err("Debian 软件包未更新到预期版本，应用未重启".into());
    }
    if !accessible(Path::new(DEB_BINARY), libc::X_OK) {
        return Err("无法执行更新后的 Debian 应用，应用未重启".into());
    }
    Ok(())
}
