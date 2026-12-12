mod plan;
use crate::host::Host;
use crate::{
    archive,
    firmware::{self, Package},
    gpt, loader,
    model::*,
    state::{Backend, JobOrigin},
    usb::{self, CHUNK_BYTES, Session, Target},
};
use chrono::Utc;
use futures_util::FutureExt;
pub(crate) use plan::FlashPreview;
use plan::{FlashPlan, PlannedWrite, Source};
use rockusb::{operation, protocol::StorageIndex};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::OwnedMutexGuard;

const CANCELLED: &str = "__RK_STUDIO_CANCELLED_AT_SAFE_BOUNDARY__";

pub(crate) async fn preview_flash(request: OperationRequest) -> Result<FlashPreview, String> {
    tokio::task::spawn_blocking(move || FlashPlan::build(&request)?.preview(&request))
        .await
        .map_err(|e| format!("生成烧录计划失败：{e}"))?
}

fn validate_batch_ranges(ranges: &mut [(u64, u64)], capacity: u64) -> Result<(), String> {
    for &(start, sectors) in ranges.iter() {
        checked_range(start, sectors, capacity)?;
    }
    ranges.sort_unstable_by_key(|range| range.0);
    if ranges
        .windows(2)
        .any(|pair| pair[0].0 + pair[0].1 > pair[1].0)
    {
        return Err("批量写入条目的目标扇区重叠；未进行写入".into());
    }
    Ok(())
}

fn validate_partition_target(
    name: &str,
    start: u64,
    sectors: Option<u64>,
    partitions: &[PartitionInfo],
) -> Result<(), String> {
    let mut named = partitions.iter().filter(|p| p.name == name);
    let partition = named.next().ok_or("所选分区已不存在，请重新读取分区表")?;
    if named.next().is_some() {
        return Err("分区名称不唯一；未执行操作".into());
    }
    if partition.start_sector != start || Some(partition.sectors) != sectors {
        return Err("分区布局已改变；未执行操作，请重新读取并确认分区".into());
    }
    Ok(())
}

pub struct Prepared {
    request: OperationRequest,
    target: Target,
    session: Option<Session>,
    capacity: Option<u64>,
    plan: Option<FlashPlan>,
    loader: Option<Source>,
}

fn checked_range(start: u64, sectors: u64, capacity: u64) -> Result<(), String> {
    if sectors == 0
        || start
            .checked_add(sectors)
            .is_none_or(|end| end > capacity || end > u32::MAX as u64 + 1)
    {
        return Err("目标扇区范围为空、溢出或超出设备实际容量".into());
    }
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < units.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.2} {}", units[unit])
    }
}

fn required_path(path: &Option<String>, label: &str) -> Result<String, String> {
    path.as_ref()
        .filter(|p| !p.trim().is_empty())
        .cloned()
        .ok_or_else(|| format!("请选择{label}"))
}

pub async fn prepare(request: OperationRequest) -> Result<Prepared, String> {
    if request.kind == OperationKind::Unpack {
        return Err("本地解包请使用 start_unpack 接口".into());
    }
    if !request.confirmed && request.kind != OperationKind::Backup {
        return Err("操作尚未确认；请重新核对设备与目标范围".into());
    }
    if request.device_id.is_empty() {
        return Err("请先选择目标设备".into());
    }
    if request.kind != OperationKind::Flash
        && (request.writes.is_some()
            || request.archive_member.is_some()
            || request.expected_plan.is_some())
    {
        return Err("只有烧录支持批量写入、压缩包或写入计划".into());
    }
    if request.partition_name.is_some()
        && !matches!(
            request.kind,
            OperationKind::Flash | OperationKind::Backup | OperationKind::Erase
        )
    {
        return Err("此操作不支持分区目标".into());
    }
    let (request, plan, loader) = tokio::task::spawn_blocking(move || {
        let mut plan = None;
        let mut loader = None;
        match request.kind {
            OperationKind::Flash => {
                let actual = FlashPlan::build(&request)?;
                if let Some(expected) = &request.expected_plan {
                    if &actual.preview(&request)?.token != expected {
                        return Err("镜像或写入计划在确认后发生变化，请重新选择并核对".to_owned());
                    }
                }
                plan = Some(actual);
            }
            OperationKind::Loader => {
                let (source, image) =
                    Source::inspect(&required_path(&request.firmware_path, "Loader")?)?;
                if image.info.kind != "loader" || request.reboot {
                    return Err("请使用 BOOT/LDR 格式的 MiniLoader；RAM 下载不支持自动重启".into());
                }
                loader = Some(source);
            }
            _ => {}
        }
        Ok::<_, String>((request, plan, loader))
    })
    .await
    .map_err(|e| format!("文件预检异常：{e}"))??;
    let mut target = usb::resolve(&request.device_id).await?;
    usb::detect_handoff(&mut target).await;
    if request.kind == OperationKind::Loader && target.info.mode != "maskrom" {
        return Err("RAM Loader 下载仅适用于 Maskrom 模式；当前 Loader 不会被替换或持久化".into());
    }
    if target.info.mode == "maskrom"
        && request.kind != OperationKind::Loader
        && !plan.as_ref().is_some_and(|plan| {
            plan.has_loader()
                || (matches!(plan, FlashPlan::Archive(..)) && request.start_sector.is_none())
        })
    {
        return Err("Maskrom 烧录需要 RKFW 内置 Loader；其他操作请先下载适配的 Loader".into());
    }
    if request.kind == OperationKind::Backup {
        let path = PathBuf::from(required_path(&request.output_path, "备份保存位置")?);
        if !path.is_absolute() || path.file_name().is_none() {
            return Err("备份路径必须为完整文件路径".into());
        }
        if path.exists() {
            return Err("备份目标已存在；请选择新文件名，原文件不会被覆盖".into());
        }
        if !path.parent().is_some_and(Path::is_dir) {
            return Err("备份目标目录不存在".into());
        }
    }
    let mut session = Session::open(&target).await?;
    let capacity = if target.info.mode == "loader"
        && matches!(
            request.kind,
            OperationKind::Flash | OperationKind::Backup | OperationKind::Erase
        ) {
        Some(session.capacity().await?)
    } else {
        None
    };
    if let Some(capacity) = capacity {
        if let Some(plan) = &plan {
            plan.validate(&request, capacity)?;
        } else {
            checked_range(
                request.start_sector.ok_or("请明确指定起始 LBA")?,
                request.sectors.ok_or("请指定正数扇区长度")?,
                capacity,
            )?;
        }
    }
    if let Some(name) = &request.partition_name {
        let capacity = capacity.ok_or("分区操作需要 Loader 模式和有效容量")?;
        let partitions = if matches!(request.kind, OperationKind::Flash | OperationKind::Erase) {
            let mut table = [0; gpt::DEVICE_PRIMARY_BYTES];
            session.read(0, &mut table).await?;
            gpt::parse_device_for_write(&table, capacity)?
                .ok_or("设备缺少有效主 GPT；未进行写入")?
        } else {
            usb::partitions(&mut session).await?
        };
        validate_partition_target(
            name,
            request.start_sector.ok_or("缺少分区起始 LBA")?,
            request.sectors,
            &partitions,
        )?;
    }
    Ok(Prepared {
        request,
        target,
        session: Some(session),
        capacity,
        plan,
        loader,
    })
}

pub fn launch(
    app: Host,
    backend: Arc<Backend>,
    prepared: Prepared,
    gate: OwnedMutexGuard<()>,
    origin: JobOrigin,
) -> Result<String, String> {
    launch_task(app, backend, prepared, gate, origin).map(|(id, _)| id)
}

pub(crate) fn launch_task(
    app: Host,
    backend: Arc<Backend>,
    mut prepared: Prepared,
    gate: OwnedMutexGuard<()>,
    origin: JobOrigin,
) -> Result<(String, tokio::task::JoinHandle<Result<String, String>>), String> {
    let id = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut entry = HistoryEntry {
        id: id.clone(),
        device: format!("{} · {}", prepared.target.info.name, prepared.target.port),
        operation: prepared.request.kind,
        file: if prepared.request.kind == OperationKind::Backup {
            prepared.request.output_path.clone()
        } else if let Some(writes) = &prepared.request.writes {
            Some(
                writes
                    .iter()
                    .map(|entry| entry.path.as_str())
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        } else {
            prepared.request.firmware_path.clone()
        },
        status: "failed".into(),
        started_at: Utc::now().to_rfc3339(),
        duration_ms: 0,
        message: "任务在完成前中断，请检查设备状态".into(),
    };
    backend.begin(&entry, cancel.clone(), origin)?;
    let job_id = id.clone();
    let task = tokio::spawn(async move {
        let start = Instant::now();
        let mut report = Reporter::new(app, backend.clone(), origin, job_id, cancel);
        report.phase("preflight", "正在检查目标设备与固件", 0, 0.0, 0.0);
        let result = std::panic::AssertUnwindSafe(prepared.run(&mut report))
            .catch_unwind()
            .await;
        if matches!(&result, Ok(Ok(())))
            && (matches!(
                prepared.request.kind,
                OperationKind::Reboot | OperationKind::Maskrom
            ) || (prepared.request.kind == OperationKind::Flash && prepared.request.reboot))
        {
            // A package flash may have reconnected to a different Loader ID.
            // Record the reset session before releasing USB or emitting success.
            backend
                .expect_reboot_disconnect(prepared.target.info.id.clone())
                .await;
        }
        let (status, message, level) = match result {
            Ok(Ok(())) => ("completed", match prepared.request.kind {
                OperationKind::Loader => "Loader RAM 下载完成".to_string(),
                OperationKind::Backup => "备份完成，文件已同步保存".to_string(),
                OperationKind::Erase => format!("擦除完成：{}", prepared.erase_target()),
                _ => "操作完成".to_string(),
            }, "success"),
            Ok(Err(e)) if e == CANCELLED => (
                "cancelled",
                report.cancel_notice.clone().unwrap_or_else(|| match report.write_state {
                    WriteState::NotStarted => "任务已取消，未写入或擦除存储".into(),
                    WriteState::Started => "已在完整 USB 块传输后取消；已写入的数据不会回滚，请勿直接启动部分烧录的设备".into(),
                    WriteState::Complete => "写入已完成，已取消后续重启".into(),
                }),
                "warning",
            ),
            error => {
                let reason = match error {
                    Ok(Err(e)) => e,
                    _ => "后台任务异常终止".into(),
                };
                let message = match report.write_state {
                    WriteState::Started => format!("操作失败：{reason}。设备可能仅部分写入或擦除；请保持连接并检查设备"),
                    WriteState::Complete => format!("写入已完成，但重启未确认：{reason}"),
                    WriteState::NotStarted if matches!(prepared.request.kind, OperationKind::Flash | OperationKind::Erase) =>
                        format!("预检失败，未写入或擦除存储：{reason}"),
                    WriteState::NotStarted => format!("操作失败：{reason}"),
                };
                ("failed", message, "error")
            }
        };
        entry.status = status.into();
        entry.duration_ms = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        entry.message = message.clone();
        // Release the claimed interface while the USB gate is still held.
        // A terminal event allows the UI to scan or start another operation.
        drop(prepared.session.take());
        drop(prepared.plan.take());
        drop(prepared.loader.take());
        let history_result = backend.finish(entry);
        let message = match history_result {
            Ok(()) => message,
            Err(e) => format!("{message}；历史保存失败：{e}"),
        };
        drop(gate);
        report.terminal(status, &message, level);
        if status == "completed" {
            Ok(message)
        } else {
            Err(message)
        }
    });
    Ok((id, task))
}

#[derive(Clone, Copy)]
enum WriteState {
    NotStarted,
    Started,
    Complete,
}

struct Reporter {
    write_state: WriteState,
    app: Host,
    backend: Arc<Backend>,
    origin: JobOrigin,
    id: String,
    cancel: Arc<AtomicBool>,
    stage: String,
    message: String,
    done: u64,
    total: u64,
    base: f64,
    span: f64,
    last: Instant,
    cancel_notice: Option<String>,
}

impl Reporter {
    fn new(
        app: Host,
        backend: Arc<Backend>,
        origin: JobOrigin,
        id: String,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            write_state: WriteState::NotStarted,
            app,
            backend,
            origin,
            id,
            cancel,
            stage: String::new(),
            message: String::new(),
            done: 0,
            total: 0,
            base: 0.0,
            span: 100.0,
            last: Instant::now(),
            cancel_notice: None,
        }
    }
    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Acquire) {
            Err(CANCELLED.into())
        } else {
            Ok(())
        }
    }
    fn start_expansion(&mut self, bytes: u64, base: f64, span: f64) -> f64 {
        if bytes == 0 {
            return base;
        }
        self.phase(
            "expanding",
            "正在展开并校验 Android sparse 镜像",
            bytes,
            base,
            span,
        );
        base + span
    }
    fn phase(&mut self, stage: &str, message: &str, total: u64, base: f64, span: f64) {
        self.stage = stage.into();
        self.message = message.into();
        self.done = 0;
        self.total = total;
        self.base = base;
        self.span = span;
        self.emit("running", "info", false);
    }
    fn label(&mut self, stage: &str, message: &str) {
        self.stage = stage.into();
        self.message = message.into();
        self.emit("running", "info", false);
    }
    fn advance(&mut self, delta: u64) {
        self.done = self.done.saturating_add(delta);
        if self.last.elapsed() >= Duration::from_millis(80)
            || (self.total > 0 && self.done >= self.total)
        {
            self.emit("running", "info", false);
        }
    }
    fn emit(&mut self, status: &str, level: &str, complete: bool) {
        let progress = if complete {
            Some(100.0)
        } else if self.total > 0 {
            Some(
                (self.base + self.span * self.done.min(self.total) as f64 / self.total as f64)
                    .min(99.9),
            )
        } else {
            None
        };
        self.backend.publish_event(
            &self.app,
            self.origin,
            OperationEvent {
                job_id: self.id.clone(),
                status: status.into(),
                stage: self.stage.clone(),
                progress,
                message: self.message.clone(),
                level: level.into(),
                timestamp: Utc::now().to_rfc3339(),
                bytes_done: (self.total > 0).then_some(self.done),
                bytes_total: (self.total > 0).then_some(self.total),
            },
        );
        self.last = Instant::now();
    }
    fn terminal(&mut self, status: &str, message: &str, level: &str) {
        self.stage = status.into();
        self.message = message.into();
        self.emit(status, level, status == "completed");
    }
}

impl Prepared {
    #[cfg(feature = "headless-cli")]
    pub(crate) fn flash_summary(&self) -> Option<String> {
        self.plan.as_ref().map(|plan| plan.summary(&self.request))
    }

    async fn run(&mut self, report: &mut Reporter) -> Result<(), String> {
        report.check()?;
        match self.request.kind {
            OperationKind::Unpack => return Err("本地解包不能作为设备任务运行".into()),
            OperationKind::Flash => {
                self.flash(report).await?;
                report.write_state = WriteState::Complete;
                if self.request.reboot {
                    report.check()?;
                    report.label("rebooting", "写入完成，正在重启设备");
                    self.session
                        .as_mut()
                        .ok_or("USB 会话已关闭")?
                        .reboot(false)
                        .await?;
                }
            }
            OperationKind::Loader => {
                let source = self.loader.as_mut().ok_or("缺少 Loader 文件")?;
                source.check()?;
                let size = source.size();
                let loader = loader::RamLoader::read(&mut source.file, 0, size)?;
                source.check()?;
                let total = loader.blobs().map(|b| b.data.len() as u64).sum();
                report.phase("loading-loader", "正在向 RAM 下载 Loader", total, 0.0, 95.0);
                upload_loader(
                    self.session.as_mut().ok_or("USB 会话已关闭")?,
                    &loader,
                    report,
                )
                .await?;
                usb::remember_handoff(&self.target);
            }
            OperationKind::Backup => self.backup(report).await?,
            OperationKind::Erase => {
                let sectors = self.request.sectors.ok_or("缺少擦除范围")?;
                let start = self.request.start_sector.ok_or("缺少擦除地址")?;
                let batch = self.erase_batch(start, sectors).await?;
                report.phase(
                    "erasing",
                    &format!("开始擦除：{}", self.erase_target()),
                    sectors * 512,
                    0.0,
                    100.0,
                );
                let mut done = 0;
                while done < sectors {
                    report.check()?;
                    let count = (sectors - done).min(batch) as u16;
                    let session = self.session.as_mut().ok_or("USB 会话已关闭")?;
                    report.write_state = WriteState::Started;
                    session.erase(start + done, count).await?;
                    done += u64::from(count);
                    report.advance(u64::from(count) * 512);
                }
            }
            OperationKind::Reboot | OperationKind::Maskrom => {
                report.label(
                    "rebooting",
                    if self.request.kind == OperationKind::Maskrom {
                        "正在请求进入 Maskrom"
                    } else {
                        "正在重启设备"
                    },
                );
                self.session
                    .as_mut()
                    .ok_or("USB 会话已关闭")?
                    .reboot(self.request.kind == OperationKind::Maskrom)
                    .await?;
            }
        }
        Ok(())
    }

    fn erase_target(&self) -> String {
        if let Some(name) = &self.request.partition_name {
            return format!("分区 {name}");
        }
        // prepare checked this non-empty range against the actual capacity.
        let sectors = self.request.sectors.expect("validated erase range");
        let start = self.request.start_sector.expect("validated erase address");
        if start == 0 && self.capacity == Some(sectors) {
            format!("全部存储（{}）", format_bytes(sectors * 512))
        } else {
            let end = start + sectors - 1;
            format!("扇区 LBA {start}–{end}（含首尾，共 {sectors} 个扇区）")
        }
    }

    // Only a whole-device eMMC erase opts into rkdeveloptool's 16 MiB batch.
    // Older Loaders can lack ReadStorage. Discard a failed probe session and
    // revalidate the original target before falling back to 128 KiB commands.
    async fn erase_batch(&mut self, start: u64, sectors: u64) -> Result<u64, String> {
        if start != 0 || Some(sectors) != self.capacity || self.request.partition_name.is_some() {
            return Ok(256);
        }
        let session = self.session.as_mut().ok_or("USB 会话已关闭")?;
        match session.execute(operation::storage()).await {
            Ok(StorageIndex::Emmc) => Ok(32 * 1024),
            Ok(_) => Ok(256),
            Err(_) => {
                drop(self.session.take());
                let target = usb::resolve(&self.target.info.id).await?;
                let mut session = Session::open(&target).await?;
                if session.capacity().await? != sectors {
                    return Err("设备容量已变化，请重新确认擦除范围".into());
                }
                self.session = Some(session);
                Ok(256)
            }
        }
    }

    async fn flash(&mut self, report: &mut Reporter) -> Result<(), String> {
        // Keep the extraction directory alive until the inspected handles close.
        let extracted;
        let mut plan = self.plan.take().ok_or("缺少烧录计划")?;
        if let FlashPlan::Archive(source, member) = &mut plan {
            source.check()?;
            report.phase("extracting", "正在解压所选镜像", 0, 0.0, 0.0);
            extracted = tokio::task::block_in_place(|| {
                archive::extract_open(
                    &mut source.file,
                    &source.path,
                    member,
                    archive::MAX_EXTRACTED_BYTES,
                    |bytes| {
                        report.check()?;
                        report.advance(bytes);
                        Ok(())
                    },
                )
            })?;
            source.check()?;
            let path = extracted.path().to_str().ok_or("解压路径不是有效 UTF-8")?;
            plan = FlashPlan::from_file(&self.request, path)?;
            if self.target.info.mode == "maskrom" && !plan.has_loader() {
                return Err("Maskrom 烧录需要内置 Loader 的 RKFW".into());
            }
            plan.validate(&self.request, self.capacity.unwrap_or(1u64 << 32))?;
            report.label("preflight", &plan.summary(&self.request));
        }
        match &mut plan {
            FlashPlan::Images(entries) => {
                write_images(
                    self.session.as_mut().ok_or("USB 会话已关闭")?,
                    entries,
                    report,
                )
                .await
            }
            FlashPlan::Package(source, package) => {
                self.flash_package(source, package, report).await
            }
            FlashPlan::Archive(..) => Err("压缩包尚未解压".into()),
        }
    }

    async fn reconnect(&mut self, report: &mut Reporter) -> Result<u64, String> {
        report.label(
            "reconnecting",
            "正在等待同一 USB 端口的 Loader，并读取烧录所需容量",
        );
        // Drop the old claim before opening the re-enumerated interface. The
        // loader may retain its enumeration identity on some boards.
        drop(self.session.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last_seen = None;
        let mut last_error = format!("USB 端口 {} 尚未出现 Rockchip 设备", self.target.port);
        while Instant::now() < deadline {
            report.check()?;
            tokio::time::sleep(Duration::from_millis(500)).await;
            report.check()?;
            if Instant::now() >= deadline {
                break;
            }
            let targets = match tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                usb::targets(),
            )
            .await
            {
                Ok(Ok(targets)) => targets,
                Ok(Err(error)) => {
                    last_error = format!("USB 枚举失败：{error}");
                    continue;
                }
                Err(_) => {
                    last_error = "USB 枚举超时".into();
                    break;
                }
            };
            let matches: Vec<_> = targets
                .into_iter()
                // PID, serial strings and bcdUSB may change (or stay the same)
                // when BootROM hands off to firmware. Keep the physical port
                // constraint and require a valid read-only protocol response.
                .filter(|d| {
                    if self.target.usb.port_chain().is_empty() {
                        d.info.id == self.target.info.id
                    } else {
                        d.port == self.target.port
                    }
                })
                .collect();
            if matches.len() > 1 {
                return Err("重枚举设备身份不唯一；未继续写入".into());
            }
            if let Some(mut target) = matches.into_iter().next() {
                let description = target.description();
                if last_seen.as_ref() != Some(&description) {
                    report.label(
                        "reconnecting",
                        &format!("检测到 {description}；正在读取容量"),
                    );
                    last_seen = Some(description.clone());
                }
                // Bound each attempt, not the Loader commands after handoff.
                let probe = Session::probe(
                    &target,
                    Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now())),
                    async |session| session.capacity().await,
                )
                .await;
                match probe {
                    Ok((session, capacity)) => {
                        report.check()?;
                        usb::mark_loader(&mut target);
                        report.label(
                            "reconnecting",
                            &format!("Loader 已响应：{description} · {capacity} 扇区"),
                        );
                        self.session = Some(session);
                        self.target = target;
                        return Ok(capacity);
                    }
                    Err(error) => last_error = format!("{description}；{error}"),
                }
            }
        }
        report.check()?;
        Err(format!(
            "等待 Loader 就绪超时（30 秒）；最后检测结果：{last_error}。请检查 Loader 适配、供电与 USB 连接"
        ))
    }

    async fn flash_package(
        &mut self,
        source: &mut Source,
        package: &Package,
        report: &mut Reporter,
    ) -> Result<(), String> {
        source.check()?;
        report.phase(
            "verifying-package",
            "正在校验升级包 RKCRC-32（写入前必须通过）",
            package.archive_length,
            0.0,
            20.0,
        );
        tokio::task::block_in_place(|| {
            firmware::verify_archive(&mut source.file, package, |bytes| {
                report.check()?;
                report.advance(bytes);
                Ok(())
            })
        })?;
        report.check()?;
        source.check()?;
        let capacity = if self.target.info.mode == "maskrom" {
            let offset = package.loader_offset.ok_or("升级包没有可用的内置 Loader")?;
            let loader = loader::RamLoader::read(&mut source.file, offset, package.loader_size)?;
            let total = loader.blobs().map(|b| b.data.len() as u64).sum();
            report.phase(
                "loading-loader",
                "正在向 RAM 下载内置 Loader",
                total,
                20.0,
                5.0,
            );
            upload_loader(
                self.session.as_mut().ok_or("USB 会话已关闭")?,
                &loader,
                report,
            )
            .await?;
            usb::remember_handoff(&self.target);
            self.reconnect(report).await?
        } else {
            self.capacity.ok_or("未读取设备容量")?
        };
        // Resolve the full persistent plan before changing any flash sector.
        report.check()?;
        self.capacity = Some(capacity);
        let disk = gpt::build(&package.parameter, capacity)?;
        let boot = package.parts.iter().find(|p| p.name == "bootloader");
        let idb_range = boot
            .map(|p| (p.offset, p.size))
            .or_else(|| package.loader_offset.map(|o| (o, package.loader_size)))
            .ok_or("升级包缺少可持久化 MiniLoader；未修改设备")?;
        let storage = self
            .session
            .as_mut()
            .ok_or("USB 会话已关闭")?
            .execute(operation::storage())
            .await?;
        if !matches!(
            storage,
            StorageIndex::Emmc | StorageIndex::Sd0 | StorageIndex::Sd1
        ) {
            return Err(format!(
                "完整升级包的 IDB 持久化目前仅支持 eMMC/SD，当前介质为 {storage}；未修改设备"
            ));
        }
        let idb = self
            .session
            .as_mut()
            .ok_or("USB 会话已关闭")?
            .idb_write(&mut source.file, idb_range.0, idb_range.1)
            .await?;
        checked_range(idb.sector, idb.data.len() as u64 / 512, capacity)?;
        let idb_end = idb.sector + idb.data.len() as u64 / 512;
        if disk
            .partitions
            .iter()
            .any(|p| idb.sector < p.start_sector + p.sectors && p.start_sector < idb_end)
            || idb.sector < 34
            || idb_end > capacity - 33
        {
            return Err("IDB 区域与 GPT/数据分区冲突；未修改设备".into());
        }
        let payloads = package.parts.iter().filter(|p| p.name != "bootloader");
        for part in payloads.clone() {
            let dest = disk
                .partitions
                .iter()
                .find(|p| p.name == part.name)
                .ok_or_else(|| format!("升级包分区 {} 不在 GPT 中", part.name))?;
            if part.start_sector != Some(dest.start_sector)
                || part.expanded_size.unwrap_or(part.size).div_ceil(512) > dest.sectors
            {
                return Err(format!(
                    "分区 {} 的镜像大小或地址与 GPT 不一致；未修改设备",
                    part.name
                ));
            }
        }
        let sparse_bytes = payloads.clone().filter_map(|part| part.expanded_size).sum();
        let write_base = report.start_expansion(sparse_bytes, 25.0, 15.0);
        let mut expanded = Vec::new();
        for part in payloads.clone() {
            report.check()?;
            expanded.push(expand_payload(
                &mut source.file,
                part.offset,
                part.size,
                part.expanded_size,
                report,
            )?);
        }
        source.check()?;
        let metadata_bytes = (disk.primary.len() + disk.backup.len() + idb.data.len()) as u64;
        let payload_bytes = payloads
            .clone()
            .map(|p| p.expanded_size.unwrap_or(p.size).div_ceil(512) * 512)
            .sum::<u64>();
        let bytes = metadata_bytes + payload_bytes;
        report.phase(
            "writing-gpt",
            "已完成写入前检查，正在写入 GPT",
            bytes,
            write_base,
            100.0 - write_base,
        );
        // Backup GPT first: interrupted writes leave the old primary readable.
        write_memory(
            self.session.as_mut().ok_or("USB 会话已关闭")?,
            capacity - 33,
            &disk.backup,
            report,
        )
        .await?;
        write_memory(
            self.session.as_mut().ok_or("USB 会话已关闭")?,
            0,
            &disk.primary,
            report,
        )
        .await?;
        report.label("writing-idb", "正在持久化 MiniLoader 到 IDB 引导区");
        write_memory(
            self.session.as_mut().ok_or("USB 会话已关闭")?,
            idb.sector,
            &idb.data,
            report,
        )
        .await?;
        for (part, mut scratch) in payloads.zip(expanded) {
            source.check()?;
            report.label("writing", &format!("正在写入分区 {}", part.name));
            let start = part.start_sector.ok_or("分区缺少写入地址")?;
            let offset = if scratch.is_some() { 0 } else { part.offset };
            write_file(
                self.session.as_mut().ok_or("USB 会话已关闭")?,
                scratch.as_mut().unwrap_or(&mut source.file),
                offset,
                part.expanded_size.unwrap_or(part.size),
                start,
                Some(report),
            )
            .await?;
        }
        source.check()
    }

    async fn backup(&mut self, report: &mut Reporter) -> Result<(), String> {
        let path = PathBuf::from(required_path(&self.request.output_path, "备份位置")?);
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("无法创建备份（不会覆盖现有文件）：{e}"))?;
        let sectors = self.request.sectors.ok_or("缺少备份范围")?;
        let start = self.request.start_sector.ok_or("缺少备份起始地址")?;
        report.phase("reading", "正在备份所选扇区范围", sectors * 512, 0.0, 100.0);
        let result = async {
            let mut buffer = vec![0; CHUNK_BYTES];
            let mut done = 0;
            while done < sectors {
                report.check()?;
                let count = (sectors - done).min((CHUNK_BYTES / 512) as u64);
                let data = &mut buffer[..count as usize * 512];
                self.session
                    .as_mut()
                    .ok_or("USB 会话已关闭")?
                    .read(start + done, data)
                    .await?;
                output
                    .write_all(data)
                    .map_err(|e| format!("备份磁盘写入失败：{e}"))?;
                done += count;
                report.advance(count * 512);
            }
            output
                .sync_all()
                .map_err(|e| format!("备份文件同步失败：{e}"))?;
            Ok::<(), String>(())
        }
        .await;
        drop(output);
        if result.is_err() {
            let partial = path.with_file_name(format!(
                "{}.partial-{}",
                path.file_name().unwrap().to_string_lossy(),
                report.id
            ));
            if let Err(e) = fs::rename(&path, &partial) {
                return Err(format!(
                    "备份未完成，{} 是不完整文件，重命名失败：{e}",
                    path.display()
                ));
            }
            if let Err(reason) = &result {
                if reason != CANCELLED {
                    return Err(format!("{reason}；不完整备份保留为 {}", partial.display()));
                }
                report.cancel_notice = Some(format!(
                    "备份已取消；不完整文件保留为 {}",
                    partial.display()
                ));
            }
        }
        result
    }
}

async fn upload_loader(
    session: &mut Session,
    loader: &loader::RamLoader,
    report: &mut Reporter,
) -> Result<(), String> {
    // Cancellation happens between complete boot entries, never in the middle
    // of a control-transfer stream (which would leave an invalid RAM loader).
    for blob in loader.blobs() {
        report.check()?;
        report.label(
            "loading-loader",
            &format!(
                "正在下载 RAM 条目 0x{:03x}（{} 字节，延迟 {} ms）",
                blob.area,
                blob.data.len(),
                blob.delay_ms
            ),
        );
        session
            .execute(operation::write_area(blob.area, blob.data))
            .await
            .map_err(|e| format!("RAM 条目 0x{:03x} 下载失败：{e}", blob.area))?;
        report.advance(blob.data.len() as u64);
        if blob.delay_ms > 0 {
            // This complete entry is a safe cancellation boundary, unlike
            // the middle of its USB control-transfer stream.
            let deadline = Instant::now() + Duration::from_millis(blob.delay_ms as u64);
            loop {
                report.check()?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
            }
        }
    }
    // rkdeveloptool DownloadBoot waits one second after the last RAM entry.
    tokio::time::sleep(Duration::from_secs(1)).await;
    Ok(())
}

fn expand_payload(
    file: &mut File,
    offset: u64,
    size: u64,
    expanded: Option<u64>,
    report: &mut Reporter,
) -> Result<Option<File>, String> {
    let Some(expected) = expanded else {
        return Ok(None);
    };
    let (scratch, actual) = tokio::task::block_in_place(|| {
        firmware::expand_sparse(file, offset, size, expected, |bytes| {
            report.check()?;
            if bytes > 0 {
                report.advance(bytes);
            }
            Ok(())
        })
    })?;
    if actual != expected {
        return Err("sparse 镜像展开长度发生变化".into());
    }
    Ok(Some(scratch))
}

async fn write_images(
    session: &mut Session,
    entries: &mut [PlannedWrite],
    report: &mut Reporter,
) -> Result<(), String> {
    // Validate all sparse payloads before the first write, including the last
    // entry in a batch. Scratch files are released on failure or cancellation.
    let sparse_bytes = entries.iter().filter_map(|entry| entry.expanded_size).sum();
    let write_base = report.start_expansion(sparse_bytes, 0.0, 20.0);
    let mut expanded = Vec::with_capacity(entries.len());
    let mut total = 0;
    for entry in entries.iter_mut() {
        report.check()?;
        entry.source.check()?;
        let size = entry.source.size();
        expanded.push(expand_payload(
            &mut entry.source.file,
            0,
            size,
            entry.expanded_size,
            report,
        )?);
        total += entry.size().div_ceil(512) * 512;
    }
    for entry in entries.iter() {
        entry.source.check()?;
    }
    report.phase(
        "writing",
        "正在写入镜像",
        total,
        write_base,
        100.0 - write_base,
    );
    for (entry, mut scratch) in entries.iter_mut().zip(expanded) {
        entry.source.check()?;
        report.label(
            "writing",
            &format!("正在写入 {} · LBA {}", entry.name, entry.start_sector),
        );
        let bytes = entry.size();
        write_file(
            session,
            scratch.as_mut().unwrap_or(&mut entry.source.file),
            0,
            bytes,
            entry.start_sector,
            Some(report),
        )
        .await?;
        entry.source.check()?;
    }
    Ok(())
}

/// Maintenance uses a single-thread runtime without job events. It shares
/// the same image plan, format checks and sector writer as interactive jobs.
#[cfg(feature = "maintenance-cli")]
pub(crate) async fn write_lba_image(
    session: &mut Session,
    start: u64,
    available: u64,
    path: &Path,
) -> Result<(), String> {
    let mut entry = PlannedWrite::open(path, None, start)?;
    let bytes = entry.size();
    let end = start.checked_add(available).ok_or("Invalid target range")?;
    checked_range(start, bytes.div_ceil(512), end)?;
    let mut scratch = if let Some(expected) = entry.expanded_size {
        let size = entry.source.size();
        let (file, actual) =
            firmware::expand_sparse(&mut entry.source.file, 0, size, expected, |_| Ok(()))?;
        if expected != actual {
            return Err("Sparse expanded length changed".into());
        }
        Some(file)
    } else {
        None
    };
    entry.source.check()?;
    let file = scratch.as_mut().unwrap_or(&mut entry.source.file);
    write_file(session, file, 0, bytes, start, None).await?;
    entry.source.check()
}

async fn write_file(
    session: &mut Session,
    file: &mut File,
    offset: u64,
    size: u64,
    start: u64,
    mut report: Option<&mut Reporter>,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("无法定位固件数据：{e}"))?;
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut done = 0;
    while done < size {
        if let Some(r) = &report {
            r.check()?;
        }
        let bytes = (size - done).min(CHUNK_BYTES as u64) as usize;
        let data = &mut buffer[..bytes.next_multiple_of(512)];
        data[bytes..].fill(0);
        file.read_exact(&mut data[..bytes])
            .map_err(|e| format!("固件读取失败（已传输 {done} 字节）：{e}"))?;
        if let Some(r) = &mut report {
            r.check()?;
            r.write_state = WriteState::Started;
        }
        let lba = start + done / 512;
        session
            .write(lba, data)
            .await
            .map_err(|e| format!("LBA {lba} 写入未确认：{e}"))?;
        if let Some(r) = &mut report {
            r.advance(data.len() as u64);
        }
        done += bytes as u64;
    }
    Ok(())
}

async fn write_memory(
    session: &mut Session,
    start: u64,
    data: &[u8],
    report: &mut Reporter,
) -> Result<(), String> {
    if data.is_empty() || data.len() % 512 != 0 {
        return Err("写入数据不是完整的 512 字节扇区".into());
    }
    for (index, chunk) in data.chunks(CHUNK_BYTES).enumerate() {
        report.check()?;
        let lba = start + (index * CHUNK_BYTES / 512) as u64;
        report.write_state = WriteState::Started;
        session.write(lba, chunk).await?;
        report.advance(chunk.len() as u64);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_ranges_reject_zero_overflow_and_device_end() {
        assert!(checked_range(0, 0, 100).is_err());
        assert!(checked_range(u64::MAX, 1, u64::MAX).is_err());
        assert!(checked_range(99, 2, 100).is_err());
        assert!(checked_range(u32::MAX as u64, 2, u64::MAX).is_err());
        assert!(checked_range(0, 100, 100).is_ok());
    }

    #[test]
    fn batch_allows_adjacency_but_rejects_overlaps() {
        assert!(validate_batch_ranges(&mut [(10, 4), (0, 10)], 100).is_ok());
        assert!(validate_batch_ranges(&mut [(10, 4), (0, 11)], 100).is_err());
        assert!(validate_batch_ranges(&mut [(0, 1), (0, 1)], 100).is_err());
        assert!(validate_batch_ranges(&mut [(99, 2)], 100).is_err());
    }

    #[test]
    fn optional_target_fields_remain_backwards_compatible() {
        let request: OperationRequest = serde_json::from_str(
            r#"{
            "deviceId":"device", "kind":"erase", "startSector":0,
            "sectors":100, "verify":false, "reboot":false, "confirmed":true
        }"#,
        )
        .unwrap();
        assert!(request.writes.is_none());
        assert!(request.partition_name.is_none());
        assert!(request.archive_member.is_none());
    }

    #[test]
    fn partition_target_rejects_stale_layout_and_unknown_name() {
        let partitions = [PartitionInfo {
            name: "boot".into(),
            start_sector: 8192,
            sectors: 1024,
            size: 1024 * 512,
        }];
        assert!(validate_partition_target("boot", 8192, Some(1024), &partitions).is_ok());
        assert!(validate_partition_target("boot", 4096, Some(1024), &partitions).is_err());
        assert!(validate_partition_target("boot", 8192, Some(2048), &partitions).is_err());
        assert!(validate_partition_target("boot", 8192, None, &partitions).is_err());
        assert!(validate_partition_target("rootfs", 8192, Some(1024), &partitions).is_err());
    }
}
