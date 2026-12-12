import type { PickedFile } from "./demo-files";
import type { FirmwareInfo, OperationRequest } from "./types";

const SECTOR_BYTES = 512;

export type AddressRow = {
  id: number;
  enabled: boolean;
  name: string;
  address: string;
  file: PickedFile | null;
};

export function size(bytes: number | null) {
  if (bytes === null) return "—";
  if (bytes === 0) return "0 B";
  const n = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), 4);
  return (bytes / 1024 ** n).toFixed(n > 1 ? 2 : 0) + " " + ["B", "KiB", "MiB", "GiB", "TiB"][n];
}

export const isAddressImage = (info?: FirmwareInfo | null) =>
  info?.kind === "raw" || info?.kind === "sparse";

export const imageWriteSize = (info: FirmwareInfo) =>
  info.kind === "sparse" ? info.expandedSize ?? null : info.size;

export function describeFirmware(info: FirmwareInfo) {
  switch (info.kind) {
    case "sparse": return `Android sparse · 文件 ${size(info.size)} · 展开 ${size(imageWriteSize(info))}`;
    case "raw": return `${size(info.size)} · RAW 磁盘镜像`;
    case "rkfw": return `${size(info.size)} · Rockchip 固件`;
    case "loader": return `${size(info.size)} · Loader`;
  }
}

export function lba(value: string): number | null {
  const input = value.trim();
  const sector = Number(input);
  return /^(?:\d+|0x[0-9a-f]+)$/i.test(input) && Number.isSafeInteger(sector) ? sector : null;
}

export function imageSectorCount(bytes: number | null): number | null {
  return bytes !== null && Number.isSafeInteger(bytes) && bytes > 0
    ? Math.ceil(bytes / SECTOR_BYTES)
    : null;
}

export function imageRangeError(start: number, sectors: number, capacity: number | null) {
  const end = start + sectors;
  if (!Number.isSafeInteger(end) || end > 2 ** 32) return "镜像写入范围超出 RockUSB 地址上限。";
  if (capacity !== null && end > Math.floor(capacity / SECTOR_BYTES)) return "镜像写入范围超出当前设备容量。";
  return null;
}

export function planAddressWrites(rows: AddressRow[], capacity: number | null) {
  const writes: NonNullable<OperationRequest["writes"]> = [];
  const ranges: { name: string; start: number; end: number; bytes: number }[] = [];
  let bytesTotal = 0;
  for (const row of rows) {
    if (!row.enabled) continue;
    const name = row.name || row.file?.name || `镜像 ${row.id}`;
    const info = row.file?.info;
    if (!row.file || !info || !isAddressImage(info)) return { error: `${name}：请选择 RAW 或 Android sparse 镜像。` };
    const start = lba(row.address);
    if (start === null) return { error: `${name}：请填写起始扇区（LBA），包括从 0 开始时。` };
    const bytes = imageWriteSize(info);
    const sectors = imageSectorCount(bytes);
    if (bytes === null || sectors === null) return { error: `${name}：无法确定镜像写入大小。` };
    const error = imageRangeError(start, sectors, capacity);
    if (error) return { error: `${name}：${error}` };
    writes.push({ name, path: row.file.path, startSector: start });
    ranges.push({ name, start, end: start + sectors, bytes });
    bytesTotal += bytes;
  }
  if (!writes.length) return { error: "请至少选择一个写入条目。" };
  if (writes.length > 128) return { error: "一次最多可写入 128 个条目。" };
  const ordered = [...ranges].sort((a, b) => a.start - b.start);
  for (let i = 1; i < ordered.length; i += 1) {
    if (ordered[i].start < ordered[i - 1].end) {
      return { error: `${ordered[i - 1].name} 和 ${ordered[i].name} 的写入范围重叠。` };
    }
  }
  return { writes, ranges, bytesTotal };
}
