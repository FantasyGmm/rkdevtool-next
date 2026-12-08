// Copyright (C) 2026 Feng Chang
// SPDX-License-Identifier: MIT
// The driver ABI and descriptor checks below are adapted from rockusb-driver
// at https://github.com/chang196700/rkdeveloptool-rs/blob/9033384034f9be361815de9e49b032b438129d81/crates/rockusb-driver/src/windows.rs
// (upstream MIT option, see LICENSE-MIT). This adaptation adds deadline-aware
// open, a Tokio blocking bridge, and cancellation when the waiter is dropped.

use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
    sync::Arc,
    time::Instant,
};
use tokio::{
    sync::{Mutex, MutexGuard},
    task::spawn_blocking,
    time::timeout_at,
};
use windows_sys::{
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
            CM_Get_Device_Interface_ListW, CM_MapCrToWin32Err, CR_BUFFER_SMALL, CR_SUCCESS,
        },
        Foundation::{
            ERROR_GEN_FAILURE, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ,
            GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            ReadFile, WriteFile,
        },
        System::{
            IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED},
            Threading::{
                CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
    },
    core::{BOOL, GUID},
};

const USB_DEVICE_INTERFACE: GUID = GUID::from_u128(0xa5dcbf10_6530_11d2_901f_00c04fb951ed);
const GET_CONFIGURATION: u32 = 0x0022_0000;
const DOWNLOAD_471: u32 = 0x8000_a000;
const DOWNLOAD_472: u32 = 0x8000_a004;
const MAX_BULK_TRANSFER: usize = 1024 * 1024;

// The app's USB gate normally serializes sessions. If its owning future is
// dropped, keep this native lease in the worker until I/O is drained and the
// handles close, so a later session cannot race the cancelled operation.
static DRIVER_GATE: Mutex<()> = Mutex::const_new(());

struct Lease {
    device: DriverDevice,
    _gate: MutexGuard<'static, ()>,
}

pub(super) struct RockusbTransport {
    lease: Option<Lease>,
    probe_deadline: Option<Instant>,
}

impl RockusbTransport {
    pub(super) async fn open(
        instance_id: &OsStr,
        probe_deadline: Option<Instant>,
    ) -> io::Result<Self> {
        let deadline = probe_deadline.unwrap_or_else(|| Instant::now() + super::TIMEOUT);
        // This timeout only waits for ownership; it never abandons started I/O.
        let gate = timeout_at(deadline.into(), DRIVER_GATE.lock())
            .await
            .map_err(|_| timed_out())?;
        let instance_id = instance_id.to_os_string();
        let lease = run_blocking(deadline, move |wait| {
            let device = DriverDevice::open(&instance_id, wait)?;
            Ok(Lease {
                device,
                _gate: gate,
            })
        })
        .await?;
        Ok(Self {
            lease: Some(lease),
            probe_deadline,
        })
    }

    pub(super) fn finish_probe(&mut self) {
        self.probe_deadline = None;
    }

    pub(super) async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let data = data.to_vec();
        self.transfer(move |device, wait| device.write(&data, wait))
            .await
    }

    pub(super) async fn read_packet(&mut self, length: usize) -> io::Result<Vec<u8>> {
        self.transfer(move |device, wait| device.read_packet(length, wait))
            .await
    }

    pub(super) async fn control_download(&mut self, index: u16, data: &[u8]) -> io::Result<()> {
        let data = data.to_vec();
        self.transfer(move |device, wait| device.control_download(index, &data, wait))
            .await
    }

    async fn transfer<T: Send + 'static>(
        &mut self,
        operation: impl FnOnce(&DriverDevice, &Wait) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let deadline = self
            .probe_deadline
            .unwrap_or_else(|| Instant::now() + super::TIMEOUT);
        let lease = self
            .lease
            .take()
            .ok_or_else(|| io::Error::other("Rockusb 会话已停止，请重新打开设备"))?;
        let (lease, result) = run_blocking(deadline, move |wait| {
            let result = operation(&lease.device, wait)?;
            Ok((lease, result))
        })
        .await?;
        self.lease = Some(lease);
        Ok(result)
    }
}

struct CancelOnDrop(Arc<OwnedHandle>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        // The worker owns another reference, so the event remains valid
        // throughout WaitForMultipleObjects even if the async caller is gone.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}

struct Wait {
    deadline: Instant,
    cancelled: Arc<OwnedHandle>,
}

impl Wait {
    fn remaining(&self) -> io::Result<std::time::Duration> {
        match unsafe { WaitForSingleObject(self.cancelled.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => return Err(cancelled()),
            WAIT_TIMEOUT => {}
            _ => return Err(io::Error::last_os_error()),
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(timed_out)
    }
}

async fn run_blocking<T: Send + 'static>(
    deadline: Instant,
    operation: impl FnOnce(&Wait) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let cancel = CancelOnDrop(Arc::new(new_event()?));
    let wait = Wait {
        deadline,
        cancelled: cancel.0.clone(),
    };
    spawn_blocking(move || {
        wait.remaining()?;
        operation(&wait)
    })
    .await
    .map_err(io::Error::other)?
}

// Configuration reads and pipe numbers are Rockusb driver ABI, not USB
// endpoint addresses. Keep the descriptor check before opening either pipe.
struct DriverDevice {
    control: OwnedHandle,
    input: OwnedHandle,
    output: OwnedHandle,
    input_packet_size: usize,
}

impl DriverDevice {
    fn open(instance_id: &OsStr, wait: &Wait) -> io::Result<Self> {
        let path = device_path(instance_id, wait)?;
        wait.remaining()?;
        let control = open_handle(
            &path,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )?;
        let mut configuration = vec![0; u16::MAX as usize];
        let actual = perform(&control, wait, |overlapped, actual| unsafe {
            DeviceIoControl(
                control.as_raw_handle(),
                GET_CONFIGURATION,
                null(),
                0,
                configuration.as_mut_ptr().cast(),
                configuration.len() as u32,
                actual,
                overlapped,
            )
        })? as usize;
        let input_packet_size = packet_size(
            configuration
                .get(..actual)
                .ok_or_else(|| invalid("Rockusb 配置描述符长度无效"))?,
        )?;
        let mut input_path = path.clone();
        input_path.push("\\PIPE00");
        wait.remaining()?;
        let input = open_handle(&input_path, GENERIC_READ, FILE_SHARE_READ)?;
        let mut output_path = path;
        output_path.push("\\PIPE01");
        wait.remaining()?;
        let output = open_handle(&output_path, GENERIC_WRITE, FILE_SHARE_WRITE)?;
        wait.remaining()?;
        Ok(Self {
            control,
            input,
            output,
            input_packet_size,
        })
    }

    fn write(&self, data: &[u8], wait: &Wait) -> io::Result<()> {
        for chunk in data.chunks(MAX_BULK_TRANSFER) {
            let actual = perform(&self.output, wait, |overlapped, actual| unsafe {
                WriteFile(
                    self.output.as_raw_handle(),
                    chunk.as_ptr(),
                    chunk.len() as u32,
                    actual,
                    overlapped,
                )
            })? as usize;
            if actual != chunk.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("Rockusb 短写：{actual}/{} 字节", chunk.len()),
                ));
            }
        }
        Ok(())
    }

    fn read_packet(&self, length: usize, wait: &Wait) -> io::Result<Vec<u8>> {
        if length == 0 {
            return Err(invalid("Rockusb 读取长度不能为零"));
        }
        // The driver requires whole-packet capacity, but a short packet
        // (including a 13-byte CSW) ends the read rather than padding it.
        let capacity = length
            .checked_next_multiple_of(self.input_packet_size)
            .filter(|&length| u32::try_from(length).is_ok())
            .ok_or_else(|| invalid("Rockusb 读取长度超出范围"))?;
        let mut data = vec![0; capacity];
        let mut total = 0;
        for chunk in data.chunks_mut(MAX_BULK_TRANSFER) {
            let actual = perform(&self.input, wait, |overlapped, actual| unsafe {
                ReadFile(
                    self.input.as_raw_handle(),
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    actual,
                    overlapped,
                )
            })? as usize;
            if actual > chunk.len() {
                return Err(invalid("Rockusb 读取超过请求容量"));
            }
            total += actual;
            if actual < chunk.len() {
                break;
            }
        }
        data.truncate(total);
        Ok(data)
    }

    fn control_download(&self, index: u16, data: &[u8], wait: &Wait) -> io::Result<()> {
        let code = match index {
            0x471 => DOWNLOAD_471,
            0x472 => DOWNLOAD_472,
            _ => return Err(invalid("不支持的 Rockusb Maskrom 下载区域")),
        };
        if data.len() > 4096 {
            return Err(invalid("Rockusb Maskrom 下载块不能超过 4096 字节"));
        }
        let actual = perform(&self.control, wait, |overlapped, actual| unsafe {
            DeviceIoControl(
                self.control.as_raw_handle(),
                code,
                data.as_ptr().cast(),
                data.len() as u32,
                null_mut(),
                0,
                actual,
                overlapped,
            )
        })? as usize;
        if actual != data.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("Rockusb 下载短写：{actual}/{} 字节", data.len()),
            ));
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Rockusb 操作超时")
}

fn cancelled() -> io::Error {
    io::Error::from_raw_os_error(ERROR_OPERATION_ABORTED as i32)
}

fn device_path(instance_id: &OsStr, wait: &Wait) -> io::Result<OsString> {
    let mut instance = instance_id.encode_wide().collect::<Vec<_>>();
    if instance.is_empty() || instance.contains(&0) {
        return Err(invalid("无效的 Windows PnP 设备实例 ID"));
    }
    instance.push(0);
    loop {
        wait.remaining()?;
        let mut length = 0;
        cm_result(unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &USB_DEVICE_INTERFACE,
                instance.as_ptr(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        })?;
        let mut paths = vec![0; length as usize];
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                &USB_DEVICE_INTERFACE,
                instance.as_ptr(),
                paths.as_mut_ptr(),
                length,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        cm_result(result)?;
        let mut paths = paths
            .split(|&unit| unit == 0)
            .take_while(|path| !path.is_empty());
        let path = paths.next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "找不到选中设备的 Rockusb 接口")
        })?;
        if paths.next().is_some() {
            return Err(invalid("选中设备没有唯一的 Rockusb 接口"));
        }
        return Ok(OsString::from_wide(path));
    }
}

fn cm_result(result: u32) -> io::Result<()> {
    if result == CR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(
            unsafe { CM_MapCrToWin32Err(result, ERROR_GEN_FAILURE) } as i32,
        ))
    }
}

fn open_handle(path: &OsStr, access: u32, sharing: u32) -> io::Result<OwnedHandle> {
    let path = path.encode_wide().chain(Some(0)).collect::<Vec<_>>();
    owned_handle(unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            sharing,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            null_mut(),
        )
    })
}

fn new_event() -> io::Result<OwnedHandle> {
    owned_handle(unsafe { CreateEventW(null(), 1, 0, null()) })
}

fn owned_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // Each successful constructor passes a newly owned Windows handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn perform(
    handle: &OwnedHandle,
    wait: &Wait,
    operation: impl FnOnce(*mut OVERLAPPED, *mut u32) -> BOOL,
) -> io::Result<u32> {
    let event = new_event()?;
    let mut overlapped = OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..OVERLAPPED::default()
    };
    let mut actual = 0;
    wait.remaining()?;
    // The caller keeps its buffer alive throughout this call; the event and
    // OVERLAPPED storage remain live until the same request is complete.
    if operation(&mut overlapped, &mut actual) == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
        let remaining = wait.deadline.saturating_duration_since(Instant::now());
        let milliseconds = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(u128::from(INFINITE - 1)) as u32;
        let events = [wait.cancelled.as_raw_handle(), event.as_raw_handle()];
        let waited = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, milliseconds) };
        if waited != WAIT_OBJECT_0 + 1 {
            let error = match waited {
                WAIT_OBJECT_0 => cancelled(),
                WAIT_TIMEOUT => timed_out(),
                _ => io::Error::last_os_error(),
            };
            // Even when cancellation races completion and returns
            // ERROR_NOT_FOUND, always drain before releasing any storage.
            unsafe {
                CancelIoEx(handle.as_raw_handle(), &overlapped);
                GetOverlappedResult(handle.as_raw_handle(), &overlapped, &mut actual, 1);
            }
            return Err(error);
        }
    }
    if unsafe { GetOverlappedResult(handle.as_raw_handle(), &overlapped, &mut actual, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(actual)
}

fn packet_size(configuration: &[u8]) -> io::Result<usize> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "不支持的 Rockusb USB 配置");
    if configuration.len() < 9
        || configuration[0] != 9
        || configuration[1] != 2
        || configuration[4] != 1
        || usize::from(u16::from_le_bytes([configuration[2], configuration[3]]))
            != configuration.len()
    {
        return Err(invalid());
    }
    let mut offset = 9;
    let mut interface = false;
    let mut endpoints = Vec::new();
    while offset < configuration.len() {
        let remaining = &configuration[offset..];
        let length = usize::from(remaining[0]);
        if length < 2 || length > remaining.len() {
            return Err(invalid());
        }
        let descriptor = &remaining[..length];
        match descriptor[1] {
            4 if descriptor.len() >= 9 => {
                if interface || descriptor[2..8] != [0, 0, 2, 0xff, 6, 5] {
                    return Err(invalid());
                }
                interface = true;
            }
            5 if interface && descriptor.len() >= 7 => {
                if descriptor[3] & 3 != 2 {
                    return Err(invalid());
                }
                endpoints.push((
                    descriptor[2],
                    usize::from(u16::from_le_bytes([descriptor[4], descriptor[5]])) & 0x7ff,
                ));
            }
            _ => {}
        }
        offset += length;
    }
    if endpoints.len() != 2
        || endpoints[0].0 & 0x80 == 0
        || endpoints[1].0 & 0x80 != 0
        || !endpoints[0].1.is_power_of_two()
        || endpoints[0].1 > 1024
    {
        return Err(invalid());
    }
    Ok(endpoints[0].1)
}
