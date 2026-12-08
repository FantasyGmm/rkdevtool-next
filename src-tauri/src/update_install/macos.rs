use serde::Deserialize;
use std::{
    ffi::{CString, OsStr},
    fs::{self, Metadata},
    io,
    mem::MaybeUninit,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tauri::{AppHandle, Manager};

const BUNDLE_NAME: &str = "RKDevTool Next.app";
const BUNDLE_ID: &str = "io.rkdevtoolnext.desktop";
const MANUAL: &str = "请打开已下载的 DMG，将新版本拖到应用程序目录手动安装";

pub(super) fn supported(app: &AppHandle) -> bool {
    installed_bundle(app).is_ok()
}

pub(super) fn install(app: &AppHandle, package: &Path, version: &str) -> Result<(), String> {
    let (installed, original) = installed_bundle(app)?;
    let parent = installed.parent().ok_or("无法定位应用的安装目录")?;
    // The replacement must be on the same filesystem as the installed bundle.
    let staging = tempfile::Builder::new()
        .prefix(".rkdevtool-update-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|err| {
            format!(
                "无法在安装目录 {} 中暂存更新：{err}。{MANUAL}",
                parent.display()
            )
        })?;
    let replacement = staging.path().join(BUNDLE_NAME);
    stage_from_image(package, &replacement, version)?;
    preserve_quarantine(package, &installed, &replacement)?;

    let current = directory(&installed)?;
    if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
        return Err("当前安装包已被其他进程替换，请重新打开应用后再更新".into());
    }
    swap_bundles(&replacement, &installed)
        .map_err(|err| format!("无法原子替换当前应用：{err}。{MANUAL}"))?;

    // The old application is now in the private staging directory. A cleanup
    // failure must not turn a committed update into a reported install failure.
    let backup = staging.path().to_owned();
    if let Err(err) = staging.close() {
        eprintln!("无法清理旧版本暂存目录 {}：{err}", backup.display());
    }
    Ok(())
}

fn installed_bundle(app: &AppHandle) -> Result<(PathBuf, Metadata), String> {
    // Use the same cached, symlink-checked path that Tauri uses when restarting.
    let executable = tauri::process::current_binary(&app.env())
        .map_err(|err| format!("无法定位当前应用：{err}"))?;
    if executable
        .components()
        .any(|component| component.as_os_str() == "AppTranslocation")
    {
        return Err(format!("当前应用由 macOS 在临时位置运行。{MANUAL}"));
    }
    let bundle = executable
        .parent()
        .filter(|path| path.file_name() == Some(OsStr::new("MacOS")))
        .and_then(Path::parent)
        .filter(|path| path.file_name() == Some(OsStr::new("Contents")))
        .and_then(Path::parent)
        .filter(|path| path.extension() == Some(OsStr::new("app")))
        .ok_or("当前程序不是已安装的 macOS 应用包")?;
    if read_only(bundle)? {
        return Err(format!("当前应用从只读映像或卷运行。{MANUAL}"));
    }
    let metadata = directory(bundle)?;
    let parent = bundle.parent().ok_or("无法定位应用的安装目录")?;
    if directory(parent)?.dev() != metadata.dev() {
        return Err(format!("当前应用包是独立挂载的卷。{MANUAL}"));
    }
    if bundle_executable(bundle, &app.package_info().version.to_string())? != executable {
        return Err("当前运行的程序与安装包的可执行文件不一致".into());
    }
    Ok((bundle.to_owned(), metadata))
}

#[derive(Deserialize)]
struct BundleInfo {
    #[serde(rename = "CFBundleIdentifier")]
    identifier: String,
    #[serde(rename = "CFBundleShortVersionString")]
    version: String,
    #[serde(rename = "CFBundleExecutable")]
    executable: String,
}

fn bundle_executable(bundle: &Path, version: &str) -> Result<PathBuf, String> {
    directory(bundle)?;
    let contents = bundle.join("Contents");
    directory(&contents)?;
    let plist = contents.join("Info.plist");
    if !metadata(&plist)?.is_file() {
        return Err("应用的 Info.plist 不是普通文件".into());
    }
    let output = run(
        Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-", "--"])
            .arg(plist),
        "无法读取应用的 Info.plist",
    )?;
    let info: BundleInfo = serde_json::from_slice(&output)
        .map_err(|err| format!("应用的 Info.plist 缺少有效的标识、版本或可执行文件：{err}"))?;
    if info.identifier != BUNDLE_ID {
        return Err(format!(
            "应用标识不符：应为 {BUNDLE_ID}，实际为 {}",
            info.identifier
        ));
    }
    if info.version != version {
        return Err(format!(
            "应用版本不符：应为 {version}，实际为 {}",
            info.version
        ));
    }

    let name = Path::new(&info.executable);
    if name.file_name() != Some(name.as_os_str()) {
        return Err("应用的可执行文件名称无效".into());
    }
    let macos = contents.join("MacOS");
    directory(&macos)?;
    let executable = macos.join(name);
    let file = metadata(&executable)?;
    if !file.is_file() || file.mode() & 0o111 == 0 {
        return Err("应用包缺少可执行的普通文件".into());
    }
    Ok(executable)
}

fn stage_from_image(package: &Path, replacement: &Path, version: &str) -> Result<(), String> {
    let root = tempfile::Builder::new()
        .prefix("rkdevtool-update-image-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|err| format!("无法创建镜像挂载目录：{err}"))?;
    let mount_root = root
        .path()
        .canonicalize()
        .map_err(|err| format!("无法定位镜像挂载目录：{err}"))?;
    let staged = (|| {
        run(
            Command::new("/usr/bin/hdiutil")
                .arg("attach")
                .arg(package)
                .args(["-readonly", "-nobrowse", "-noautoopen", "-mountroot"])
                .arg(&mount_root),
            "无法挂载更新镜像",
        )?;
        let mounts = mounted_volumes(&mount_root)?;
        let [volume] = mounts.as_slice() else {
            return Err("更新镜像必须包含一个可挂载的卷".into());
        };
        if !read_only(volume)? {
            return Err("更新镜像未以只读方式挂载".into());
        }
        let source = volume.join(BUNDLE_NAME);
        bundle_executable(&source, version)?;
        run(
            Command::new("/usr/bin/ditto")
                .args(["--rsrc", "--extattr", "--qtn", "--acl"])
                .arg(source)
                .arg(replacement),
            "无法复制新版本应用包",
        )?;
        bundle_executable(replacement, version)?;
        Ok(())
    })();
    // Unmount even if attachment, inspection or copying failed. The installed
    // bundle is not touched until this succeeds.
    if let Err(err) = detach_volumes(&mount_root) {
        let _ = root.keep(); // Do not recurse into a still-mounted volume.
        let prefix = staged.err().map_or(String::new(), |err| format!("{err}；"));
        return Err(format!(
            "{prefix}无法卸载更新镜像（{}）：{err}。请在磁盘工具中推出镜像后重试",
            mount_root.display()
        ));
    }
    staged
}

fn mounted_volumes(root: &Path) -> Result<Vec<PathBuf>, String> {
    let device = directory(root)?.dev();
    let entries = fs::read_dir(root).map_err(|err| format!("无法检查镜像挂载目录：{err}"))?;
    let mut mounts = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|err| format!("无法读取镜像挂载点：{err}"))?
            .path();
        let mounted = match fs::symlink_metadata(&path) {
            Ok(entry) => entry.is_dir() && entry.dev() != device,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(format!("无法检查镜像挂载点 {}：{err}", path.display())),
        };
        if mounted {
            mounts.push(path);
        }
    }
    Ok(mounts)
}

fn detach_volumes(root: &Path) -> Result<(), String> {
    let mut failure = None;
    for volume in mounted_volumes(root)? {
        // Detaching the first partition may already have detached the whole image.
        if !mounted_volumes(root)?.contains(&volume) {
            continue;
        }
        if run(
            Command::new("/usr/bin/hdiutil").arg("detach").arg(&volume),
            "无法正常推出更新镜像",
        )
        .is_err()
            && mounted_volumes(root)?.contains(&volume)
        {
            let force_result = run(
                Command::new("/usr/bin/hdiutil")
                    .arg("detach")
                    .arg(&volume)
                    .arg("-force"),
                "无法强制推出更新镜像",
            );
            if let Err(err) = force_result {
                failure = Some(err);
            }
        }
    }
    if !mounted_volumes(root)?.is_empty() {
        return Err(failure.unwrap_or_else(|| "镜像仍处于挂载状态".into()));
    }
    Ok(())
}

fn preserve_quarantine(package: &Path, installed: &Path, replacement: &Path) -> Result<(), String> {
    let preserve = || {
        let target = c_path(replacement)?;
        let attr = c"com.apple.quarantine";
        let read = |path: &CString, value: *mut libc::c_void, size| {
            // SAFETY: path and name are NUL-terminated; value is null for a
            // length query, otherwise it points to size writable bytes.
            let len = unsafe {
                libc::getxattr(
                    path.as_ptr(),
                    attr.as_ptr(),
                    value,
                    size,
                    0,
                    libc::XATTR_NOFOLLOW,
                )
            };
            if len >= 0 {
                Ok(Some(len as usize))
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOATTR) {
                    Ok(None)
                } else {
                    Err(err)
                }
            }
        };
        if read(&target, std::ptr::null_mut(), 0)?.is_some() {
            return Ok(());
        }
        // ditto preserves the source bundle's attributes. If it has no
        // quarantine attribute, retain the image's or installed bundle's mark.
        for path in [package, installed] {
            let source = c_path(path)?;
            let Some(size) = read(&source, std::ptr::null_mut(), 0)? else {
                continue;
            };
            if size == 0 {
                continue;
            }
            let mut value = vec![0u8; size];
            if let Some(len) = read(&source, value.as_mut_ptr().cast(), size)? {
                // SAFETY: target and attr are C strings; value holds at least len bytes.
                let result = unsafe {
                    libc::setxattr(
                        target.as_ptr(),
                        attr.as_ptr(),
                        value.as_ptr().cast(),
                        len,
                        0,
                        libc::XATTR_NOFOLLOW | libc::XATTR_CREATE,
                    )
                };
                if result != 0 {
                    return Err(io::Error::last_os_error());
                }
                break;
            }
        }
        Ok(())
    };
    preserve().map_err(|err| format!("无法保留应用的 macOS 隔离标记：{err}。{MANUAL}"))
}

fn swap_bundles(replacement: &Path, installed: &Path) -> io::Result<()> {
    let replacement = c_path(replacement)?;
    let installed = c_path(installed)?;
    // SAFETY: Both paths are NUL-terminated and remain valid through the call.
    let result =
        unsafe { libc::renamex_np(replacement.as_ptr(), installed.as_ptr(), libc::RENAME_SWAP) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn read_only(path: &Path) -> Result<bool, String> {
    let path = c_path(path).map_err(|err| format!("无法读取卷路径：{err}"))?;
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: path is NUL-terminated and stat points to valid writable storage.
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(format!(
            "无法检查应用所在的卷：{}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: A successful statfs initialized the output.
    Ok(unsafe { stat.assume_init() }.f_flags & libc::MNT_RDONLY as u32 != 0)
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}

fn directory(path: &Path) -> Result<Metadata, String> {
    let entry = metadata(path)?;
    if !entry.is_dir() {
        return Err(format!("应用包中的路径 {} 不是真实目录", path.display()));
    }
    Ok(entry)
}

fn metadata(path: &Path) -> Result<Metadata, String> {
    fs::symlink_metadata(path).map_err(|err| format!("无法检查 {}：{err}", path.display()))
}

fn run(command: &mut Command, action: &str) -> Result<Vec<u8>, String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("{action}：{err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("{action}：{}", output.status)
        } else {
            format!("{action}：{stderr}")
        });
    }
    Ok(output.stdout)
}
