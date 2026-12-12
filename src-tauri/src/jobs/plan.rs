//! The same host-side plan drives confirmation and execution. Device limits
//! are checked again under the USB gate, never inferred from the scan cache.
use super::{checked_range, required_path, validate_batch_ranges};
use crate::{
    archive,
    firmware::{self, Image, Package},
    model::{OperationKind, OperationRequest},
};
use serde::Serialize;
use std::{
    fs::{File, Metadata},
    path::{Path, PathBuf},
};

pub(super) struct Source {
    pub file: File,
    pub path: PathBuf,
    metadata: Metadata,
}

impl Source {
    fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path
            .as_ref()
            .canonicalize()
            .map_err(|e| format!("无法定位镜像：{e}"))?;
        if !path.is_file() {
            return Err("请选择普通镜像文件".into());
        }
        let file = File::open(&path).map_err(|e| format!("无法打开镜像：{e}"))?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        Ok(Self {
            file,
            path,
            metadata,
        })
    }

    pub fn inspect(path: impl AsRef<Path>) -> Result<(Self, Image), String> {
        let mut source = Self::open(path)?;
        // Maintenance also accepts non-UTF-8 paths. Only the display label is
        // lossy; inspection and writing both use the original file handle.
        let image = firmware::inspect_open(&source.path.to_string_lossy(), &mut source.file)?;
        source.check()?;
        Ok((source, image))
    }

    pub fn size(&self) -> u64 {
        self.metadata.len()
    }

    pub fn check(&self) -> Result<(), String> {
        archive::unchanged(
            &self.metadata,
            &self.file.metadata().map_err(|e| e.to_string())?,
        )
    }
}

pub(super) struct PlannedWrite {
    pub source: Source,
    pub name: String,
    pub start_sector: u64,
    pub expanded_size: Option<u64>,
}

impl PlannedWrite {
    pub fn open(path: &Path, name: Option<&str>, start: u64) -> Result<Self, String> {
        let (source, image) = Source::inspect(path)?;
        let label = name.unwrap_or(&image.info.name).to_owned();
        Self::new(source, image, label, start)
    }

    fn new(source: Source, image: Image, name: String, start_sector: u64) -> Result<Self, String> {
        if !matches!(image.info.kind.as_str(), "raw" | "sparse") {
            return Err(format!("{name} 不是 RAW 或 Android sparse 镜像"));
        }
        Ok(Self {
            source,
            name,
            start_sector,
            expanded_size: image.info.expanded_size,
        })
    }

    pub fn size(&self) -> u64 {
        self.expanded_size.unwrap_or_else(|| self.source.size())
    }
}

pub(super) enum FlashPlan {
    Images(Vec<PlannedWrite>),
    Package(Source, Package),
    Archive(Source, String),
}

#[derive(Serialize)]
pub(crate) struct FlashPreview {
    pub summary: String,
    pub token: String,
}

impl FlashPlan {
    pub fn build(request: &OperationRequest) -> Result<Self, String> {
        if request.kind != OperationKind::Flash {
            return Err("只有烧录操作可以生成写入计划".into());
        }
        let plan = if let Some(writes) = &request.writes {
            if !(1..=128).contains(&writes.len())
                || request.firmware_path.is_some()
                || request.sectors.is_some()
                || request.start_sector.is_some()
                || request.partition_name.is_some()
                || request.archive_member.is_some()
            {
                return Err("批量写入须包含 1–128 个条目，不能混用单文件、分区或压缩包参数".into());
            }
            let mut entries = Vec::with_capacity(writes.len());
            for entry in writes {
                entries.push(PlannedWrite::open(
                    Path::new(&entry.path),
                    Some(&entry.name),
                    entry.start_sector,
                )?);
            }
            Self::Images(entries)
        } else {
            let path = required_path(&request.firmware_path, "固件文件")?;
            if let Some(member) = &request.archive_member {
                let mut source = Source::open(&path)?;
                let index = archive::inspect_open(&mut source.file, &source.path)?;
                if !index.entries.iter().any(|entry| &entry.name == member) {
                    return Err("压缩包中不存在所选镜像，请重新选择".into());
                }
                source.check()?;
                Self::Archive(source, member.clone())
            } else {
                Self::from_file(request, &path)?
            }
        };
        plan.validate(request, 1u64 << 32)?;
        Ok(plan)
    }

    pub fn from_file(request: &OperationRequest, path: &str) -> Result<Self, String> {
        let (source, image) = Source::inspect(path)?;
        if let Some(package) = image.package {
            if request.start_sector.is_some()
                || request.sectors.is_some()
                || request.partition_name.is_some()
            {
                return Err("RKFW/RKAF 必须按包内布局烧录，请移除地址和分区参数".into());
            }
            return Ok(Self::Package(source, package));
        }
        if image.info.kind == "loader" {
            return Err("MiniLoader 不能作为磁盘镜像写入；请使用下载 Loader 功能".into());
        }
        let start = request
            .start_sector
            .ok_or("RAW / sparse 必须明确指定起始 LBA（包括 0）或分区")?;
        let name = image.info.name.clone();
        Ok(Self::Images(vec![PlannedWrite::new(
            source, image, name, start,
        )?]))
    }

    pub fn validate(&self, request: &OperationRequest, capacity: u64) -> Result<(), String> {
        if request.partition_name.is_some() && request.sectors.is_none() {
            return Err("分区操作必须提供准确的分区长度".into());
        }
        if let Some(limit) = request.sectors {
            checked_range(
                request.start_sector.ok_or("请明确指定起始 LBA")?,
                limit,
                capacity,
            )?;
        }
        if let Self::Images(entries) = self {
            let mut ranges = Vec::with_capacity(entries.len());
            for entry in entries {
                let sectors = entry.size().div_ceil(512);
                if request.sectors.is_some_and(|limit| sectors > limit) {
                    return Err("镜像展开后大于所选目标范围；未进行写入".into());
                }
                ranges.push((entry.start_sector, sectors));
            }
            validate_batch_ranges(&mut ranges, capacity)?;
        }
        Ok(())
    }

    pub fn has_loader(&self) -> bool {
        matches!(self, Self::Package(_, package) if package.loader_offset.is_some())
    }

    pub fn summary(&self, request: &OperationRequest) -> String {
        let range = |start: u64, bytes: u64| {
            format!(
                "LBA {start}–{}（{bytes} 字节）",
                start.saturating_add(bytes.div_ceil(512) - 1)
            )
        };
        let mut lines = Vec::new();
        if let Some(name) = &request.partition_name {
            lines.push(format!("目标分区：{name:?}"));
        }
        match self {
            Self::Images(entries) => {
                for entry in entries {
                    let format = if entry.expanded_size.is_some() {
                        "sparse 展开后"
                    } else {
                        "RAW"
                    };
                    let label = if request.writes.is_some() {
                        format!("{:?} · {:?}", entry.name, entry.source.path)
                    } else {
                        format!("{:?}", entry.name)
                    };
                    lines.push(format!(
                        "{label} · {format} · {}",
                        range(entry.start_sector, entry.size())
                    ));
                }
            }
            Self::Package(_, package) => {
                let loader = if package.loader_offset.is_some() {
                    "Maskrom 时加载内置 Loader"
                } else {
                    "需要 Loader"
                };
                lines.push(format!(
                    "整包 · {loader} · 更新主备 GPT 和 IDB（仅 eMMC/SD）"
                ));
                for part in &package.parts {
                    if let Some(start) = part.start_sector {
                        let size = part.expanded_size.unwrap_or(part.size);
                        lines.push(format!("{} · {}", part.name, range(start, size)));
                    }
                }
            }
            Self::Archive(_, member) => {
                let target = match request.start_sector {
                    Some(start) => format!("仅 RAW / sparse，从 LBA {start} 写入"),
                    None => "仅 RKFW/RKAF，按包内布局更新 GPT、IDB 和分区".into(),
                };
                lines.push(format!("解压 {member:?} 后检查格式与范围：{target}"));
            }
        }
        if let Some(bound) = request.sectors {
            lines.push(format!("目标上限：{bound} 个扇区"));
        }
        lines.join("\n")
    }

    pub fn preview(&self, request: &OperationRequest) -> Result<FlashPreview, String> {
        let sources: Vec<_> = match self {
            Self::Images(entries) => entries.iter().map(|entry| &entry.source).collect(),
            Self::Package(source, _) | Self::Archive(source, _) => vec![source],
        };
        let stamps: Vec<_> = sources
            .iter()
            .map(|s| {
                (
                    &s.path,
                    s.size(),
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        (
                            s.metadata.dev(),
                            s.metadata.ino(),
                            s.metadata.ctime(),
                            s.metadata.ctime_nsec(),
                        )
                    },
                    s.metadata
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()),
                )
            })
            .collect();
        let summary = self.summary(request);
        // A comparison snapshot, not an authorization credential. Approval and
        // device-side preflight remain mandatory even for an identical plan.
        let token = serde_json::to_string(&(&request.device_id, request.reboot, &summary, stamps))
            .map_err(|e| e.to_string())?;
        Ok(FlashPreview { summary, token })
    }
}
