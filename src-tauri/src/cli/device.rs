use crate::{
    host::Host,
    jobs,
    model::{OperationKind, OperationRequest},
    state::{Backend, JobOrigin},
};
use std::{
    ffi::OsString,
    fmt,
    io::{self, Write},
    sync::Arc,
    time::Duration,
};

const LOADER_HELP: &str = "Usage: rkdevcli loader FILE --device ID --allow-device-write

Download a Rockchip MiniLoader (BOOT/LDR) to RAM on a Maskrom device (alias: db).
Use scan to find the device ID. This does not write persistent storage or reboot
the device. Success confirms the RAM transfer, not that the Loader has taken
over. Ctrl+C requests cancellation at a safe boundary; wait for the command to
exit before disconnecting.";

pub(super) fn run_loader(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let mut file = None;
    let mut device_id = None;
    let mut allow_write = false;
    while let Some(arg) = args.next() {
        match arg.to_str().ok_or("Loader arguments must be valid UTF-8")? {
            "--help" | "-h" => {
                println!("{LOADER_HELP}");
                return Ok(());
            }
            "--device" if device_id.is_none() => {
                device_id = Some(option_value(&mut args, "--device", "ID")?);
            }
            "--allow-device-write" if !allow_write => allow_write = true,
            path if file.is_none() && !path.is_empty() && !path.starts_with('-') => {
                file = Some(path.to_owned());
            }
            _ => {
                return Err(format!(
                    "Unexpected loader argument {arg:?}\n\n{LOADER_HELP}"
                ));
            }
        }
    }

    let file = file.ok_or("loader requires FILE; see loader --help")?;
    let device_id =
        device_id.ok_or("loader requires an explicit --device ID; use scan to find it")?;
    if !allow_write {
        return Err(
            "loader requires --allow-device-write to authorize writing to device RAM".into(),
        );
    }
    run_operation(write_request(OperationKind::Loader, device_id, file))
}

pub(super) fn option_value(
    args: &mut impl Iterator<Item = OsString>,
    option: &str,
    label: &str,
) -> Result<String, String> {
    let value = args
        .next()
        .ok_or_else(|| format!("{option} requires {label}"))?
        .into_string()
        .map_err(|_| format!("{label} must be valid UTF-8"))?;
    if value.trim().is_empty() || value.starts_with('-') {
        return Err(format!("{option} requires {label}"));
    }
    Ok(value)
}

pub(super) fn write_request(
    kind: OperationKind,
    device_id: String,
    file: String,
) -> OperationRequest {
    OperationRequest {
        device_id,
        kind,
        firmware_path: Some(file),
        output_path: None,
        start_sector: None,
        sectors: None,
        _legacy_verify: None,
        reboot: false,
        confirmed: true,
        writes: None,
        archive_member: None,
        partition_name: None,
        expected_plan: None,
    }
}

pub(super) fn run_operation(request: OperationRequest) -> Result<(), String> {
    super::run_async(execute(request))
}

async fn execute(mut request: OperationRequest) -> Result<(), String> {
    let kind = request.kind;
    let (command, label) = match kind {
        OperationKind::Flash => ("flash", "Flash"),
        OperationKind::Loader => ("loader", "Loader"),
        _ => return Err("Unsupported standalone write operation".into()),
    };
    let file = request
        .firmware_path
        .as_deref()
        .ok_or("Missing input file")?;
    super::input_file(file)?;
    let device_id = request.device_id.clone();

    let prefix = format!("rkdevtool-{command}-");
    let mut temporary = tempfile::Builder::new();
    temporary.prefix(&prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = temporary
        .tempdir()
        .map_err(|e| format!("Cannot create temporary {command} state directory: {e}"))?;
    let backend = Arc::new(Backend::load(directory.path().to_owned())?);

    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    stderr_line(format_args!(
        "Preflight: checking {file:?} for device {device_id:?}"
    ));
    let (prepared, gate, target_description) = {
        let preflight = async {
            resolve_partition_target(&backend, &mut request).await?;
            let reboot = request.reboot;
            let (prepared, gate) = crate::prepare_operation(&backend, request).await?;
            let description = if kind == OperationKind::Flash {
                let summary = prepared
                    .flash_summary()
                    .ok_or("No write plan was prepared for this image")?;
                let reboot = if reboot { "yes" } else { "no" };
                format!("reboot: {reboot}\n{summary}")
            } else {
                "RAM only; no persistent storage write or reboot".into()
            };
            Ok::<_, String>((prepared, gate, description))
        };
        tokio::pin!(preflight);
        tokio::select! {
            biased;
            signal = &mut interrupt => return Err(preflight_interrupt(signal, command, label)),
            result = &mut preflight => result.map_err(|e| format!("{label} preflight failed: {e}"))?,
        }
    };

    stderr_line(format_args!(
        "{label} target: device {device_id:?}, {target_description}"
    ));
    // Preparation can finish in the same poll that an interrupt arrives.
    tokio::select! {
        biased;
        signal = &mut interrupt => return Err(preflight_interrupt(signal, command, label)),
        () = std::future::ready(()) => {}
    }

    let (id, mut task) = jobs::launch_task(
        Host::default(),
        backend.clone(),
        prepared,
        gate,
        JobOrigin::Cli,
    )?;
    let mut interrupted = false;
    let mut progress = tokio::time::interval(Duration::from_millis(500));
    progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_progress = String::new();
    let result = loop {
        tokio::select! {
            biased;
            result = &mut task => break result,
            signal = &mut interrupt, if !interrupted => {
                interrupted = true;
                let cancellation = backend.cancel(&id);
                match signal {
                    Ok(()) => stderr_line(format_args!("Ctrl+C received; waiting for the {command} task to stop safely.")),
                    Err(e) => stderr_line(format_args!("Ctrl+C handler failed ({e}); requesting safe cancellation.")),
                }
                if let Err(e) = cancellation {
                    stderr_line(format_args!("Could not request cancellation ({e}); waiting for the {command} result."));
                }
            }
            _ = progress.tick() => report_progress(&backend, &id, &mut last_progress),
        }
    }
    .map_err(|e| format!("{label} task stopped unexpectedly: {e}"))??;
    stderr_line(format_args!("{label} complete: {result}"));
    if kind == OperationKind::Loader {
        stderr_line(format_args!(
            "Loader handoff is not yet verified; run rkdevcli scan to check the mode and current device ID."
        ));
    }
    Ok(())
}

async fn resolve_partition_target(
    backend: &Backend,
    request: &mut OperationRequest,
) -> Result<(), String> {
    let Some(name) = request.partition_name.as_deref() else {
        return Ok(());
    };
    let mut matches = crate::partitions(backend, &request.device_id)
        .await?
        .into_iter()
        .filter(|partition| partition.name == name);
    let partition = matches
        .next()
        .ok_or_else(|| format!("No GPT partition named {name:?}"))?;
    if matches.next().is_some() {
        return Err(format!("Ambiguous GPT partition name {name:?}"));
    }
    request.start_sector = Some(partition.start_sector);
    request.sectors = Some(partition.sectors);
    Ok(())
}

fn preflight_interrupt(signal: io::Result<()>, command: &str, label: &str) -> String {
    match signal {
        Ok(()) => format!("{label} cancelled before writing"),
        Err(e) => format!("Cannot listen for Ctrl+C; {command} did not start: {e}"),
    }
}

fn report_progress(backend: &Backend, id: &str, last: &mut String) {
    let Ok(events) = backend.operation_events(Some(id), 1) else {
        return;
    };
    let Some(event) = events.first().filter(|event| event.status == "running") else {
        return;
    };
    let line = match event.progress {
        Some(percent) => format!("[{} {percent:.1}%] {}", event.stage, event.message),
        None => format!("[{}] {}", event.stage, event.message),
    };
    if *last != line {
        stderr_line(format_args!("{line}"));
        *last = line;
    }
}

fn stderr_line(message: fmt::Arguments<'_>) {
    // A closed progress stream must not unwind and tear down an active job.
    let _ = writeln!(io::stderr(), "{message}");
}
