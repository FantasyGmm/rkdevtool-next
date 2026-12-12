import {
  ChevronDown, FileArchive, FileCode2, FileImage, FolderOpen, LoaderCircle,
  PlugZap, RefreshCw, TriangleAlert, Usb, X, Zap,
} from "lucide-react";
import { native } from "./bridge";
import type { ArchiveSelection } from "./demo-files";
import { deviceDisplayName, modeLabel } from "./device-display";
import { describeFirmware, isAddressImage, size } from "./flash-images";
import type { DeviceInfo, FirmwareInfo } from "./types";

type FlashWorkspaceProps = {
  device: DeviceInfo | null;
  multipleDevices: boolean;
  scanning: boolean;
  refresh: () => void;
  loadingLoader: boolean;
  loadLoader: () => void;
  firmware: FirmwareInfo | null;
  archive: ArchiveSelection | null;
  archiveOpen: boolean;
  changeArchiveOpen: (open: boolean) => void;
  selectArchiveMember: (name: string) => void;
  browserFile: boolean;
  address: string;
  addressError: string | null;
  changeAddress: (address: string) => void;
  inspecting: boolean;
  dragging: boolean;
  changeDragging: (dragging: boolean) => void;
  dropFile: (files: FileList) => void;
  chooseFirmware: () => void;
  clearFirmware: () => void;
  busy: boolean;
  reading: boolean;
  ready: boolean;
  canFlashFromMaskrom: boolean;
  showTaskStatus: boolean;
  reboot: boolean;
  changeReboot: (value: boolean) => void;
  prepareFlash: () => void;
};

export function FlashWorkspace({
  device, multipleDevices, scanning, refresh, loadingLoader, loadLoader,
  firmware, archive, archiveOpen, changeArchiveOpen, selectArchiveMember, browserFile,
  address, addressError, changeAddress, inspecting, dragging, changeDragging, dropFile,
  chooseFirmware, clearFirmware, busy, reading, ready, canFlashFromMaskrom,
  showTaskStatus, reboot, changeReboot, prepareFlash,
}: FlashWorkspaceProps) {
  const deviceTitle = deviceDisplayName(device);
  const chipModel = device?.mode === "loader" ? device.chipModel?.trim() : null;
  const fileName = archive
    ? archive.name + (archive.selected ? " › " + archive.selected : "")
    : firmware?.name;
  const usableArchive = archive && (archive.sample || native);
  const addressEnabled = !!usableArchive || isAddressImage(firmware);
  const addressHint = usableArchive
    ? "留空仅烧录固件包；填写 LBA 则仅写入 RAW 或 Android sparse 镜像（从扇区 0 写入也须填写）。"
    : isAddressImage(firmware) ? "填写写入起始扇区（LBA），从扇区 0 写入也须填写。" : null;
  const addressDescription = [addressHint && "flash-address-hint", addressError && "flash-address-error"]
    .filter(Boolean).join(" ");

  return (
    <div className="flash-workspace">
      <div className="flash-panels">
        <section className="panel device-panel" aria-label="目标设备">
          <div className="panel-heading">
            <h2>目标设备</h2>
            <button className="text-button" onClick={refresh} disabled={busy || scanning}>
              <RefreshCw size={14} className={scanning ? "spin" : ""} />
              {scanning ? "扫描中" : "刷新"}
            </button>
          </div>
          <div className="device-main">
            <div className="field-icon"><Usb size={22} /></div>
            <div className="device-selection">
              <strong className="single-device-name" title={deviceTitle}>
                {device ? deviceTitle : multipleDevices ? "请断开多余设备" : "未连接设备"}
              </strong>
            </div>
            {device && (
              <>
                <span className={"mode-badge" + (device.mode === "maskrom" ? " amber" : "")}>
                  {modeLabel(device.mode)}
                </span>
                {device.mode === "maskrom" && (
                  <button className="button secondary" disabled={busy || reading} onClick={loadLoader}>
                    {loadingLoader ? <LoaderCircle size={15} className="spin" /> : <PlugZap size={15} />}
                    {loadingLoader ? "加载中…" : "加载 Loader"}
                  </button>
                )}
              </>
            )}
          </div>
          <div className="device-details-section">
            <dl className="device-details" aria-label="设备详情">
              <div>
                <dt>Chip ID</dt>
                <dd title={chipModel || device?.chip || undefined}>{chipModel || device?.chip || "—"}</dd>
              </div>
              <div>
                <dt>USB 标识</dt>
                <dd title={device ? `${device.vid}:${device.pid}` : undefined}>{device ? `${device.vid}:${device.pid}` : "—"}</dd>
              </div>
              <div>
                <dt>存储容量</dt>
                <dd>{size(device?.capacity ?? null)}</dd>
              </div>
              <div className="device-connection-detail">
                <dt>连接位置</dt>
                <dd title={device?.connection}>{device?.connection || "—"}</dd>
              </div>
            </dl>
          </div>
        </section>
        <section className="panel firmware-panel" aria-label="固件文件">
          <div className="panel-heading">
            <h2>固件文件</h2>
            <label className="raw-address" title={!addressEnabled ? "固件包按自身布局写入" : undefined}>
              <span>起始扇区（LBA）</span>
              <input
                aria-label="起始扇区"
                className="address-input"
                value={address}
                placeholder={addressEnabled ? "如 0x0" : undefined}
                aria-invalid={!inspecting && !!addressError}
                aria-describedby={!inspecting && addressDescription ? addressDescription : undefined}
                onChange={(e) => changeAddress(e.target.value)}
                disabled={busy || inspecting || !addressEnabled}
              />
            </label>
          </div>
          <div
            className={"file-drop" + (fileName ? " has-file" : "") + (dragging ? " dragging" : "")}
            onDragOver={(e) => {
              e.preventDefault();
              if (!busy && !inspecting) changeDragging(true);
            }}
            onDragLeave={() => changeDragging(false)}
            onDrop={(e) => {
              e.preventDefault();
              changeDragging(false);
              if (!native && !busy && !inspecting) dropFile(e.dataTransfer.files);
            }}
          >
            <div className="field-icon">
              {inspecting ? <LoaderCircle size={22} className="spin" /> : archive ? <FileArchive size={22} /> : <FileImage size={22} />}
            </div>
            <div className="file-description">
              <h3 title={fileName}>
                {inspecting ? "正在读取文件…" : fileName || "选择或拖入固件"}
              </h3>
              {fileName && (
                <p title={firmware?.kind === "sparse" ? describeFirmware(firmware) : undefined}>
                  {archive
                    ? (archive.size ? size(archive.size) + " · " : "") +
                      (archive.kind === "stream" ? "压缩镜像" : "压缩包") +
                      (firmware?.kind === "sparse" ? " · 展开 " + size(firmware.expandedSize ?? null) : "")
                    : firmware ? describeFirmware(firmware) : ""}
                </p>
              )}
            </div>
            <button className="button secondary" disabled={busy || inspecting} onClick={chooseFirmware}>
              <FolderOpen size={15} />
              {fileName ? "更换…" : "选择文件…"}
            </button>
            {fileName && (
              <button className="icon-button" aria-label="移除固件" title="移除固件"
                disabled={busy || inspecting} onClick={clearFirmware}>
                <X size={16} />
              </button>
            )}
          </div>
          {browserFile && <div className="inline-unavailable">已读取本地文件头 · 浏览器仅预览识别结果，实际烧录请使用桌面应用。</div>}
          {archive && (usableArchive ? (
            <details className="archive-contents" open={archiveOpen}
              onToggle={(e) => changeArchiveOpen(e.currentTarget.open)}>
              <summary className="archive-heading">
                <span>{archive.kind === "stream" ? "目标镜像" : "包内文件"}</span>
                {!archive.selected && <span>选择一个镜像</span>}
                <ChevronDown size={14} />
              </summary>
              {archive.entries.map((entry) => {
                const selectable = /\.img$/i.test(entry.name);
                return (
                  <label key={entry.name} className={"archive-entry" + (!selectable ? " unavailable" : "")}>
                    <input type="radio" name="archive-image" checked={archive.selected === entry.name}
                      disabled={!selectable || busy} onChange={() => selectArchiveMember(entry.name)} />
                    {selectable ? <FileImage size={15} /> : <FileCode2 size={15} />}
                    <span title={entry.name}>{entry.name}</span>
                    <small>{entry.size ? size(entry.size) : "解压后确认"}</small>
                  </label>
                );
              })}
            </details>
          ) : <div className="inline-unavailable">请先解压文件，再选择目标镜像。</div>)}
          {!inspecting && addressHint && <p id="flash-address-hint" className="inline-unavailable">{addressHint}</p>}
          {!inspecting && addressError && <p id="flash-address-error" className="field-error">{addressError}</p>}
          {firmware && !inspecting && firmware.warnings.length > 0 && (
            <div className="firmware-warnings" role="status">
              <TriangleAlert size={15} />
              <div>{firmware.warnings.map((warning, i) => <p key={i}>{warning}</p>)}</div>
            </div>
          )}
        </section>
      </div>
      {!showTaskStatus && <section className="flash-action" aria-label="烧录选项与操作">
        <div className="write-options">
          <label>
            <input type="checkbox" checked={reboot} disabled={busy} onChange={(e) => changeReboot(e.target.checked)} />
            完成后重启
          </label>
        </div>
        <button className="button primary start-button" disabled={!ready || busy}
          title={device?.mode === "maskrom" && !canFlashFromMaskrom ? "请先加载 Loader" : undefined}
          onClick={prepareFlash}>
          <Zap size={16} /> 开始烧录…
        </button>
      </section>}
    </div>
  );
}
