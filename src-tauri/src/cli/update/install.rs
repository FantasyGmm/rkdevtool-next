use crate::release_update::{self, Asset};
use std::{
    env,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

#[cfg(unix)]
const BINARY: &str = "rkdevcli";
#[cfg(windows)]
const BINARY: &str = "rkdevcli.exe";
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;

pub(super) struct Target {
    path: PathBuf,
    original: Metadata,
}

impl Target {
    pub(super) fn current() -> Result<Self, String> {
        let path = env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|e| format!("Cannot resolve the running CLI executable: {e}"))?;
        let original = executable_metadata(&path)?;
        Ok(Self { path, original })
    }

    pub(super) async fn install(self, asset: &Asset) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or("The CLI executable has no parent directory")?;
        let _lock = install_lock(parent).map_err(|e| {
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists
            ) {
                format!(
                    "Another CLI update is using the installation directory {}",
                    parent.display()
                )
            } else {
                install_error("lock the installation", parent, e)
            }
        })?;
        self.ensure_unchanged()?;

        // Stage beside the target so the replacement and its rollback use same-volume renames.
        // On Windows, this directory inherits the installation directory's access controls.
        let mut builder = tempfile::Builder::new();
        builder.prefix(".rkdevcli-update-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let stage = builder
            .tempdir_in(parent)
            .map_err(|e| install_error("create a staging directory", parent, e))?;
        let candidate = stage.path().join(BINARY);
        let previous = stage.path().join(format!("previous-{BINARY}"));

        eprintln!("Downloading {}…", asset.filename);
        let downloaded = release_update::download(asset, stage.path(), |_, _| {}).await?;
        let archive = asset.clone();
        let output = candidate.clone();
        let original = self.original.clone();
        tokio::task::spawn_blocking(move || {
            // Read the verified file handle, not a new open of the downloaded path.
            let verified = release_update::verify_file(&archive, &downloaded)?;
            extract(verified, &output, &original)
                .map_err(|e| format!("Cannot extract CLI update: {e}"))?;
            fs::remove_file(&downloaded)
                .map_err(|e| format!("Cannot remove the staged update archive: {e}"))
        })
        .await
        .map_err(|e| format!("Cannot finish staging the CLI update: {e}"))??;

        verify_version(&candidate, stage.path(), &asset.version).await?;
        self.ensure_unchanged()?;

        #[cfg(unix)]
        let backup = fs::hard_link(&self.path, &previous);
        #[cfg(windows)]
        let backup = fs::rename(&self.path, &previous);
        backup.map_err(|e| install_error("preserve the existing executable", &self.path, e))?;

        if let Err(e) = fs::rename(&candidate, &self.path) {
            let message = install_error("replace the executable", &self.path, e);
            // Unix leaves the old name in place if the replacement rename fails.
            #[cfg(unix)]
            return Err(message);
            #[cfg(windows)]
            return Err(restore(stage, &previous, &self.path, message));
        }
        if let Err(message) = verify_version(&self.path, stage.path(), &asset.version).await {
            return Err(restore(stage, &previous, &self.path, message));
        }
        println!(
            "Installed rkdevcli {} at {}",
            asset.version,
            self.path.display()
        );
        if let Err(e) = fs::remove_file(&previous) {
            // Windows can rename a mapped executable but may not delete it until it exits.
            stage.keep();
            eprintln!(
                "Previous executable retained at {} ({e}). You can remove it and its staging directory once earlier rkdevcli processes have exited.",
                previous.display()
            );
        }
        Ok(())
    }

    fn ensure_unchanged(&self) -> Result<(), String> {
        let installed = executable_metadata(&self.path)?;
        let mut same = installed.len() == self.original.len()
            && installed.modified().ok() == self.original.modified().ok();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            same &= (installed.dev(), installed.ino(), installed.mode())
                == (
                    self.original.dev(),
                    self.original.ino(),
                    self.original.mode(),
                );
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            same &= installed.creation_time() == self.original.creation_time()
                && installed.file_attributes() == self.original.file_attributes();
        }
        if !same {
            return Err("The installed executable changed during the update. Run the CLI from its installation path and try again.".into());
        }
        Ok(())
    }
}

fn executable_metadata(path: &Path) -> Result<Metadata, String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| install_error("inspect the executable", path, e))?;
    if !metadata.is_file() {
        return Err(format!(
            "The installed executable is not a regular file: {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o6000 != 0 {
            return Err(format!(
                "Cannot self-update a setuid or setgid executable: {}",
                path.display()
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "Cannot self-update a Windows reparse point: {}",
                path.display()
            ));
        }
    }
    Ok(metadata)
}

#[cfg(unix)]
fn install_lock(parent: &Path) -> io::Result<File> {
    use std::os::fd::AsRawFd;

    let dir = File::open(parent)?;
    // SAFETY: the descriptor remains open for the lifetime of the returned lock.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(dir)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn install_lock(parent: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::{
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE},
    };

    OpenOptions::new()
        .access_mode(GENERIC_WRITE | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .create_new(true)
        .open(parent.join(".rkdevcli-update.lock"))
}

fn install_error(action: &str, path: &Path, error: io::Error) -> String {
    let mut message = format!("Cannot {action} at {}: {error}", path.display());
    if error.kind() == io::ErrorKind::PermissionDenied {
        message.push_str(". The current account needs write and replacement permission in the installation directory; use `rkdevcli update` to download the archive instead.");
    }
    message
}

fn restore(stage: TempDir, previous: &Path, target: &Path, error: String) -> String {
    match fs::rename(previous, target) {
        Ok(()) => format!("{error}. Restored the previous executable."),
        Err(restore) => {
            stage.keep();
            format!(
                "{error}. Could not restore {}: {restore}. The previous executable is retained at {}.",
                target.display(),
                previous.display()
            )
        }
    }
}

async fn verify_version(path: &Path, cwd: &Path, version: &str) -> Result<(), String> {
    let expected = format!("rkdevcli {version}");
    let mut child = tokio::process::Command::new(path)
        .arg("--version")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Cannot run {} --version: {e}", path.display()))?;
    let mut output = Vec::new();
    let stdout = child
        .stdout
        .take()
        .ok_or("Cannot capture CLI version output")?;
    let check = tokio::time::timeout(Duration::from_secs(10), async {
        stdout
            .take(expected.len() as u64 + 3)
            .read_to_end(&mut output)
            .await?;
        child.wait().await
    })
    .await;
    let check = match check {
        Ok(result) => result.map_err(|e| format!("Cannot read {} --version: {e}", path.display())),
        Err(_) => Err(format!("Version check timed out for {}", path.display())),
    };
    let status = match check {
        Ok(status) => status,
        Err(message) => {
            // Reap only the version probe before trying to restore the old path on Windows.
            let _ = child.kill().await;
            return Err(message);
        }
    };
    let reported = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(&output);
    if !status.success() || reported != expected.as_bytes() {
        return Err(format!(
            "Version check failed for {} ({status}; expected {expected})",
            path.display()
        ));
    }
    Ok(())
}

fn extract(mut archive: File, target: &Path, original: &Metadata) -> io::Result<()> {
    archive.rewind()?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    extract_binary(archive, &mut output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        output.set_permissions(fs::Permissions::from_mode(
            original.permissions().mode() & 0o777,
        ))?;
    }
    #[cfg(windows)]
    let _ = original;
    output.sync_all()
}

#[cfg(unix)]
fn extract_binary(archive: File, output: &mut File) -> io::Result<()> {
    let mut archive = tar::Archive::new(flate2::read::MultiGzDecoder::new(archive));
    let mut members = archive.entries()?.raw(true);
    {
        let mut entry = members.next().transpose()?.ok_or_else(bad_archive)?;
        if entry.path_bytes().as_ref() != BINARY.as_bytes()
            || !entry.header().entry_type().is_file()
        {
            return Err(bad_archive());
        }
        let size = entry.size();
        copy_binary(&mut entry, size, output)?;
    }
    if let Some(member) = members.next() {
        member?;
        return Err(bad_archive());
    }
    // The tar reader stops at the first zero block. Read the remaining padding
    // to verify the gzip trailer and reject hidden entries after that block.
    let mut trailer = Vec::new();
    const MAX_PADDING: u64 = 64 * 1024;
    archive
        .into_inner()
        .take(MAX_PADDING + 1)
        .read_to_end(&mut trailer)?;
    if trailer.len() < 512
        || trailer.len() as u64 > MAX_PADDING
        || trailer.iter().any(|&byte| byte != 0)
    {
        return Err(bad_archive());
    }
    Ok(())
}

#[cfg(windows)]
fn extract_binary(mut archive: File, output: &mut File) -> io::Result<()> {
    use std::io::SeekFrom;

    // The release ZIP has one entry and no comment. Check the on-disk count
    // before opening it because ZipArchive's name index can collapse duplicates.
    let directory_end = archive.seek(SeekFrom::End(-22))?;
    let mut end = [0; 22];
    archive.read_exact(&mut end)?;
    if &end[..12] != b"PK\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00" || end[20..] != [0; 2] {
        return Err(bad_archive());
    }
    let directory_size = u32::from_le_bytes(end[12..16].try_into().unwrap()) as u64;
    let directory_start = u32::from_le_bytes(end[16..20].try_into().unwrap()) as u64;
    if directory_size < 46 || directory_start + directory_size != directory_end {
        return Err(bad_archive());
    }
    archive.seek(SeekFrom::Start(directory_start))?;
    let mut header = [0; 46];
    archive.read_exact(&mut header)?;
    let field_len = |offset: usize| u16::from_le_bytes([header[offset], header[offset + 1]]) as u64;
    if &header[..4] != b"PK\x01\x02"
        || directory_size != 46 + field_len(28) + field_len(30) + field_len(32)
    {
        return Err(bad_archive());
    }

    let mut archive = zip::ZipArchive::new(archive)?;
    if archive.len() != 1 {
        return Err(bad_archive());
    }
    let mut entry = archive.by_index(0)?;
    if entry.name_raw() != BINARY.as_bytes()
        || !entry.is_file()
        || entry
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
    {
        return Err(bad_archive());
    }
    let size = entry.size();
    copy_binary(&mut entry, size, output)
}

fn copy_binary(input: &mut impl Read, size: u64, output: &mut File) -> io::Result<()> {
    if size == 0 || size > MAX_BINARY_BYTES || io::copy(&mut input.take(size + 1), output)? != size
    {
        return Err(bad_archive());
    }
    Ok(())
}

fn bad_archive() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("expected exactly one nonempty regular file named {BINARY} (at most 128 MiB)"),
    )
}
