mod install;

use crate::release_update::{self, Package};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{self, PathBuf},
};

const HELP: &str = "Usage: rkdevcli update [--check | --output-dir DIR | --install]

--check checks for a newer release without downloading an archive.
--install downloads, verifies and replaces the current executable in place.
Otherwise, download and verify the CLI archive in an existing directory
(the current directory by default). Extract it and replace rkdevcli yourself.";

enum Action {
    Check,
    Download(PathBuf),
    Install(install::Target),
}

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let mut check_only = false;
    let mut install = false;
    let mut output_dir = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!("{HELP}");
                return Ok(());
            }
            Some("--check") if !check_only => check_only = true,
            Some("--install") if !install => install = true,
            Some("--output-dir") if output_dir.is_none() => {
                output_dir = Some(
                    args.next()
                        .filter(|value| {
                            !value.is_empty() && !value.to_string_lossy().starts_with("--")
                        })
                        .ok_or("--output-dir requires a directory")?,
                );
            }
            _ => return Err(format!("Invalid update option {arg:?}\n\n{HELP}")),
        }
    }
    let action = match (install, check_only, output_dir) {
        (true, false, None) => Action::Install(install::Target::current()?),
        (true, _, _) => {
            return Err("--install cannot be used with --check or --output-dir".into());
        }
        (false, true, Some(_)) => {
            return Err("--check and --output-dir cannot be used together".into());
        }
        (false, true, None) => Action::Check,
        (false, false, output_dir) => {
            let directory = path::absolute(output_dir.unwrap_or_else(|| ".".into()))
                .map_err(|e| format!("Invalid output directory: {e}"))?;
            let shown = directory.display();
            let metadata = fs::metadata(&directory)
                .map_err(|e| format!("Cannot access output directory {shown}: {e}"))?;
            if !metadata.is_dir() {
                return Err(format!("Not a directory: {shown}"));
            }
            Action::Download(directory)
        }
    };

    super::run_async(async move {
        let current_version = env!("CARGO_PKG_VERSION");
        let Some(asset) = release_update::check(Package::Cli).await? else {
            println!("rkdevcli {current_version} is up to date.");
            return Ok(());
        };
        let directory = match action {
            Action::Install(target) => return target.install(&asset).await,
            Action::Check => {
                println!(
                    "Update available: rkdevcli {} (installed: {current_version}, archive: {}).\nRun rkdevcli update --install to install it, or rkdevcli update to download it without installing.",
                    asset.version, asset.filename
                );
                return Ok(());
            }
            Action::Download(directory) => directory,
        };

        let _ = writeln!(io::stderr(), "Downloading {}…", asset.filename);
        let verified = release_update::download(&asset, &directory, |_, _| {}).await?;
        println!("Verified update archive: {}", verified.display());
        let (extract, binary) = if cfg!(windows) {
            (
                "Extract the ZIP archive (Extract All in Explorer)",
                "rkdevcli.exe",
            )
        } else {
            ("Extract it with tar -xzf <archive>", "rkdevcli")
        };
        println!(
            "{extract}, then manually replace your existing {binary} with the extracted copy. Run rkdevcli --version to check the replacement."
        );
        Ok(())
    })
}
