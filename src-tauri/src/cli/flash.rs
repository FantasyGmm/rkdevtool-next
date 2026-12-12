use super::device;
use crate::model::OperationKind;
use std::ffi::OsString;

const HELP: &str = "Usage: rkdevcli flash FILE --device ID --allow-flash
       [--start-sector LBA | --partition NAME] [--reboot]

An RKFW/RKAF package uses its own layout and does not take a range selector.
RAW and Android sparse images require a start LBA (decimal or 0x hexadecimal,
in 512-byte sectors) or an exact GPT partition name. Sparse images must fit
after expansion. Use scan to find the device ID. The device is not rebooted
unless --reboot is supplied. Ctrl+C requests cancellation at a safe boundary;
sectors already written are not rolled back.";

enum Target {
    StartSector(u64),
    Partition(String),
}

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let mut file = None;
    let mut device_id = None;
    let mut target = None;
    let mut allow_flash = false;
    let mut reboot = false;
    while let Some(arg) = args.next() {
        match arg.to_str().ok_or("Flash arguments must be valid UTF-8")? {
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            "--device" if device_id.is_none() => {
                device_id = Some(device::option_value(&mut args, "--device", "ID")?);
            }
            "--allow-flash" if !allow_flash => allow_flash = true,
            "--reboot" if !reboot => reboot = true,
            "--start-sector" | "--partition" if target.is_some() => {
                return Err("Specify only one of --start-sector LBA or --partition NAME".into());
            }
            "--start-sector" => {
                let value = device::option_value(&mut args, "--start-sector", "LBA")?;
                target = Some(Target::StartSector(parse_start_sector(&value)?));
            }
            "--partition" => {
                let name = device::option_value(&mut args, "--partition", "NAME")?;
                target = Some(Target::Partition(name));
            }
            path if file.is_none() && !path.is_empty() && !path.starts_with('-') => {
                file = Some(path.to_owned());
            }
            _ => return Err(format!("Unexpected flash argument {arg:?}\n\n{HELP}")),
        }
    }

    let file = file.ok_or("flash requires FILE; see flash --help")?;
    let device_id =
        device_id.ok_or("flash requires an explicit --device ID; use scan to find it")?;
    if !allow_flash {
        return Err("flash requires --allow-flash to authorize writing to the device".into());
    }
    let mut request = device::write_request(OperationKind::Flash, device_id, file);
    request.reboot = reboot;
    match target {
        Some(Target::StartSector(lba)) => request.start_sector = Some(lba),
        Some(Target::Partition(name)) => request.partition_name = Some(name),
        None => {}
    }
    device::run_operation(request)
}

fn parse_start_sector(value: &str) -> Result<u64, String> {
    let (digits, radix) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .map_or((value, 10), |digits| (digits, 16));
    if digits.is_empty() || !digits.chars().all(|digit| digit.is_digit(radix)) {
        return Err(format!(
            "Invalid --start-sector {value:?}; expected a decimal or 0x-prefixed hexadecimal LBA"
        ));
    }
    u64::from_str_radix(digits, radix)
        .map_err(|_| format!("--start-sector {value:?} exceeds the 64-bit LBA range"))
}
