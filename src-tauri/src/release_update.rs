//! Check and download official GitHub Release packages without executing them.
use reqwest::{Client, StatusCode, header, redirect::Policy};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

const LATEST_API: &str = "https://api.github.com/repos/FantasyGmm/rkdevtool-next/releases/latest";
const RELEASES: &str = "https://github.com/FantasyGmm/rkdevtool-next/releases";

#[derive(Clone, Copy)]
pub(crate) enum Package {
    Gui,
    Debian,
    Cli,
}

impl Package {
    // Keep these names aligned with the files published by desktop-build.yml.
    fn filename(self, version: &Version) -> Result<String, String> {
        let (prefix, suffix) = match (self, std::env::consts::OS, std::env::consts::ARCH) {
            (Self::Gui, "macos", "aarch64") => ("RKDevTool-Next", "macos-arm64.dmg"),
            (Self::Gui, "windows", "x86_64") => ("RKDevTool-Next", "windows-x64-setup.exe"),
            (Self::Gui, "linux", "x86_64") => ("RKDevTool-Next", "linux-x64.AppImage"),
            (Self::Debian, "linux", "x86_64") => ("RKDevTool-Next", "linux-x64.deb"),
            (Self::Cli, "macos", "aarch64") => ("RKDevTool-Next-CLI", "macos-arm64.tar.gz"),
            (Self::Cli, "windows", "x86_64") => ("RKDevTool-Next-CLI", "windows-x64.zip"),
            (Self::Cli, "linux", "x86_64") => ("RKDevTool-Next-CLI", "linux-x64.tar.gz"),
            _ => return Err("当前平台没有对应类型的官方更新包".into()),
        };
        Ok(format!("{prefix}_{version}_{suffix}"))
    }
}

#[derive(Clone)]
pub(crate) struct Asset {
    pub version: String,
    pub filename: String,
    url: String,
    size: u64,
    sha256: [u8; 32],
}

impl Asset {
    fn verify_digest(&self, size: u64, hasher: Sha256) -> Result<(), String> {
        if size != self.size {
            return Err(format!(
                "更新包大小不符：应为 {} 字节，实际为 {size} 字节",
                self.size
            ));
        }
        let sha256: [u8; 32] = hasher.finalize().into();
        if sha256 != self.sha256 {
            return Err("更新包的 SHA-256 与 GitHub 发布信息不符".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
}

fn parse_sha256(value: &str) -> Option<[u8; 32]> {
    let hex = value.strip_prefix("sha256:")?.as_bytes();
    if hex.len() != 64 {
        return None;
    }
    let mut digest = [0; 32];
    for (byte, pair) in digest.iter_mut().zip(hex.chunks_exact(2)) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *byte = ((high << 4) | low) as u8;
    }
    Some(digest)
}

fn client(timeout: Duration, redirects: Policy) -> Result<Client, String> {
    Client::builder()
        .user_agent(concat!("RKDevTool-Next/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .https_only(true)
        .referer(false)
        .redirect(redirects)
        .build()
        .map_err(|e| format!("无法初始化 GitHub 客户端：{e}"))
}

pub(crate) async fn check(package: Package) -> Result<Option<Asset>, String> {
    let response = client(Duration::from_secs(20), Policy::none())?
        .get(LATEST_API)
        .header(header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("无法检查 GitHub 发布版本：{e}"))?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => {
            return Err("GitHub 上没有可用的正式发行版，或当前无法访问该发行版（HTTP 404）".into());
        }
        status => return Err(format!("无法检查 GitHub 发布版本：HTTP {status}")),
    }
    let release = response
        .json::<Release>()
        .await
        .map_err(|e| format!("无法读取 GitHub 发布信息：{e}"))?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let tag = release.tag_name;
    let version = tag
        .strip_prefix('v')
        .and_then(|version| Version::parse(version).ok())
        .ok_or_else(|| format!("无法识别 GitHub 发布标签：{tag}"))?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))
        .map_err(|e| format!("无法识别当前应用版本：{e}"))?;
    if !version.pre.is_empty() || !version.cmp_precedence(&current).is_gt() {
        return Ok(None);
    }

    let filename = package.filename(&version)?;
    let mut matches = release
        .assets
        .into_iter()
        .filter(|asset| asset.name == filename);
    let asset = matches
        .next()
        .ok_or_else(|| format!("GitHub 发行版 {tag} 缺少更新包 {filename}"))?;
    if matches.next().is_some() {
        return Err(format!("GitHub 发行版 {tag} 包含多个同名更新包 {filename}"));
    }
    if asset.state != "uploaded" || asset.size == 0 {
        return Err(format!("GitHub 更新包 {filename} 为空或尚未上传完成"));
    }
    let url = asset.browser_download_url;
    let expected_url = format!("{RELEASES}/download/{tag}/{filename}");
    // A SemVer build identifier can contain '+', which GitHub may escape in the URL.
    if url.replace("%2B", "+") != expected_url {
        return Err(format!(
            "更新包 {filename} 的下载地址不属于本项目的对应 GitHub 发行版"
        ));
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(parse_sha256)
        .ok_or_else(|| format!("GitHub 更新包 {filename} 缺少有效的 SHA-256"))?;
    Ok(Some(Asset {
        version: version.to_string(),
        filename,
        url,
        size: asset.size,
        sha256,
    }))
}

fn release_redirects() -> Policy {
    Policy::custom(|attempt| {
        let url = attempt.url();
        if attempt.previous().len() <= 5
            && url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && matches!(
                url.host_str(),
                Some(
                    "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                        | "github-releases.githubusercontent.com"
                )
            )
        {
            attempt.follow()
        } else {
            attempt.error("GitHub 更新包的下载重定向异常")
        }
    })
}

pub(crate) async fn download(
    asset: &Asset,
    directory: &Path,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<PathBuf, String> {
    // Use only the basename bound to the verified Release URL, never a caller-supplied path.
    if asset
        .url
        .rsplit('/')
        .next()
        .map(|name| name.replace("%2B", "+"))
        .as_deref()
        != Some(asset.filename.as_str())
    {
        return Err("更新包的文件名已变化，请重新检查更新".into());
    }
    let path = directory.join(&asset.filename);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            reuse(asset, &path).await?;
            progress(asset.size, asset.size);
            return Ok(path);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("无法检查 {}：{e}", path.display())),
    }

    let mut response = client(Duration::from_secs(600), release_redirects())?
        .get(&asset.url)
        .header(header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|e| format!("无法从 GitHub 下载更新包：{}", e.without_url()))?;
    if response.status() != StatusCode::OK {
        return Err(format!(
            "无法从 GitHub 下载更新包：HTTP {}",
            response.status()
        ));
    }
    if response
        .content_length()
        .is_some_and(|size| size != asset.size)
    {
        return Err("下载响应声明的文件大小与 GitHub 发布信息不符".into());
    }

    let temp = tempfile::Builder::new()
        .prefix(".rkdevtool-update-")
        .suffix(".part")
        .rand_bytes(16)
        .tempfile_in(directory)
        .map_err(|e| format!("无法在 {} 中创建下载临时文件：{e}", directory.display()))?;
    let file = temp
        .as_file()
        .try_clone()
        .map_err(|e| format!("无法访问下载临时文件：{e}"))?;
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    progress(0, asset.size);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("GitHub 更新包下载中断：{}", e.without_url()))?
    {
        size = size
            .checked_add(chunk.len() as u64)
            .filter(|size| *size <= asset.size)
            .ok_or("下载的数据超过 GitHub 发布信息中的更新包大小")?;
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("无法写入更新包：{e}"))?;
        hasher.update(&chunk);
        if size < asset.size {
            progress(size, asset.size);
        }
    }
    asset.verify_digest(size, hasher)?;
    // Tokio may buffer the last write; flush to surface any write error before publishing.
    file.flush()
        .await
        .map_err(|e| format!("无法写入更新包：{e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("无法保存更新包：{e}"))?;
    drop(file);
    let metadata = temp
        .as_file()
        .metadata()
        .map_err(|e| format!("无法检查下载临时文件：{e}"))?;
    if metadata.len() != asset.size {
        return Err("保存的文件大小与 GitHub 发布信息不符".into());
    }
    ensure_same_file(temp.path(), &metadata)?;
    make_appimage_executable(asset, temp.as_file())?;

    match temp.persist_noclobber(&path) {
        Ok(_) => {}
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            drop(e);
            reuse(asset, &path).await?;
        }
        Err(e) => return Err(format!("无法保存 {}：{}", path.display(), e.error)),
    }
    progress(asset.size, asset.size);
    Ok(path)
}

async fn reuse(asset: &Asset, path: &Path) -> Result<(), String> {
    let asset = asset.clone();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        verify_file(&asset, &path)
            .and_then(|file| make_appimage_executable(&asset, &file))
            .map_err(|e| {
                format!(
                    "无法复用同名文件 {}：{e}。请将该文件移走或改名后重试。",
                    path.display()
                )
            })
    })
    .await
    .map_err(|e| format!("无法校验已有的更新包：{e}"))?
}

fn open_package(asset: &Asset, path: &Path) -> Result<(File, Metadata), String> {
    let entry = fs::symlink_metadata(path).map_err(|e| format!("无法检查更新包：{e}"))?;
    if !is_regular(&entry) {
        return Err("更新包不是普通文件".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("无法读取更新包：{e}"))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("无法检查更新包：{e}"))?;
    if !is_regular(&metadata) {
        return Err("更新包不是普通文件".into());
    }
    if metadata.len() != asset.size {
        return Err(format!(
            "更新包大小不符：应为 {} 字节，实际为 {} 字节",
            asset.size,
            metadata.len()
        ));
    }
    Ok((file, metadata))
}

/// On Windows, keep the returned handle alive through the OS handoff to block writes and deletion.
pub(crate) fn verify_file(asset: &Asset, path: &Path) -> Result<File, String> {
    let (file, metadata) = open_package(asset, path)?;
    let mut hasher = Sha256::new();
    let size = io::copy(&mut (&file).take(asset.size.saturating_add(1)), &mut hasher)
        .map_err(|e| format!("无法读取更新包：{e}"))?;
    asset.verify_digest(size, hasher)?;
    ensure_same_file(path, &metadata)?;
    Ok(file)
}

/// Downloads is user-visible. Install only from a private copy, and hash the exact bytes
/// the native installer will consume (including when the Downloads entry has since changed).
#[cfg(feature = "desktop")]
pub(crate) fn stage_for_install(
    asset: &Asset,
    source: &Path,
    directory: &Path,
) -> Result<(PathBuf, File), String> {
    let (input, _) = open_package(asset, source)?;
    let path = directory.join(&asset.filename);
    #[cfg(windows)]
    {
        // CopyFile retains alternate data streams (including Zone.Identifier).
        // The open source handle denies writes and deletion until the copy is done.
        fs::copy(source, &path).map_err(|e| format!("无法暂存安装包：{e}"))?;
        drop(input);
    }
    #[cfg(not(windows))]
    {
        let mut output =
            File::create_new(&path).map_err(|e| format!("无法创建安装暂存文件：{e}"))?;
        io::copy(
            &mut (&input).take(asset.size.saturating_add(1)),
            &mut output,
        )
        .and_then(|_| output.sync_all())
        .map_err(|e| format!("无法暂存安装包：{e}"))?;
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            // Keep extended attributes such as com.apple.quarantine when staging a reused DMG.
            if unsafe {
                libc::fcopyfile(
                    input.as_raw_fd(),
                    output.as_raw_fd(),
                    std::ptr::null_mut(),
                    libc::COPYFILE_XATTR,
                )
            } != 0
            {
                return Err(format!(
                    "无法保留安装包的扩展属性：{}",
                    io::Error::last_os_error()
                ));
            }
        }
    }
    let verified = verify_file(asset, &path)?;
    Ok((path, verified))
}

fn is_regular(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_file()
}

fn ensure_same_file(path: &Path, opened: &Metadata) -> Result<(), String> {
    let entry = fs::symlink_metadata(path).map_err(|e| format!("无法检查更新包：{e}"))?;
    if !is_regular(&entry) {
        return Err("更新包不是普通文件".into());
    }
    if entry.len() != opened.len() {
        return Err("更新包在校验时发生变化".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (entry.dev(), entry.ino()) != (opened.dev(), opened.ino()) {
            return Err("更新包在校验时发生变化".into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn make_appimage_executable(asset: &Asset, file: &File) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if asset.filename.ends_with(".AppImage") {
        let metadata = file
            .metadata()
            .map_err(|e| format!("无法检查 AppImage 文件权限：{e}"))?;
        let mut permissions = metadata.permissions();
        if permissions.mode() & 0o100 == 0 {
            if metadata.nlink() != 1 {
                return Err("无法为存在其他硬链接的 AppImage 添加执行权限".into());
            }
            permissions.set_mode(permissions.mode() | 0o100);
            file.set_permissions(permissions)
                .map_err(|e| format!("无法为 AppImage 添加执行权限：{e}"))?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn make_appimage_executable(_: &Asset, _: &File) -> Result<(), String> {
    Ok(())
}
