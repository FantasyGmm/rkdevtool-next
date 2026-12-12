import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type {
  AppUpdate,
  AppUpdateProgress,
  DeviceInfo,
  DeviceQuery,
  DeviceReport,
  ArchiveInfo,
  FirmwareInfo,
  FlashPreview,
  HistoryEntry,
  McpSettingsDraft,
  McpStatus,
  McpStorageState,
  OperationEvent,
  OperationRequest,
  PartitionInfo,
  RuntimeInfo,
} from "./types";

export const native = isTauri();
const preview = new URLSearchParams(location.search);
export const demo = !native && preview.get("demo") === "1";

type FileDialog =
  | { kind: "open" | "loader" | "directory" }
  | { kind: "save"; name: string; log: boolean };
const choosePath = (request: FileDialog) => invoke<string | null>("choose_path", { request });
const requireDesktopUpdater = () => {
  if (!native) throw new Error("应用更新仅在桌面版可用");
};

export const examplePackage: FirmwareInfo = {
  path: "/demo/OrangePi_5_RK3588S_Android12.img",
  name: "OrangePi_5_RK3588S_Android12.img",
  size: 3875536896,
  kind: "rkfw",
  hasEmbeddedLoader: true,
  model: "Orange Pi 5",
  manufacturer: "Orange Pi",
  partitions: [
    { name: "uboot", size: 4194304, startSector: 16384 },
    { name: "boot", size: 67108864, startSector: 32768 },
    { name: "recovery", size: 100663296, startSector: 163840 },
    { name: "super", size: 3699376128, startSector: 360448 },
  ],
  warnings: [],
};
const examplePartitions = examplePackage.partitions;
const exampleImageKind = demo ? preview.get("image") : null;
export const exampleFirmware: FirmwareInfo = exampleImageKind === "raw" || exampleImageKind === "sparse"
  ? {
      path: exampleImageKind === "raw" ? "/demo/rockchip-debian.img" : "/demo/android-sparse.img",
      name: exampleImageKind === "raw" ? "rockchip-debian.img" : "android-sparse.img",
      size: exampleImageKind === "raw" ? 3875536896 : 943718400,
      expandedSize: exampleImageKind === "sparse" ? 2147483648 : undefined,
      kind: exampleImageKind,
      hasEmbeddedLoader: false,
      model: null,
      manufacturer: null,
      partitions: [],
      warnings: [],
    }
  : examplePackage;
const exampleDevice: DeviceInfo = {
  id: "demo-rk3588",
  name: "Rockchip USB 设备",
  chip: "",
  chipModel: null,
  mode: "maskrom",
  vid: "2207",
  pid: "350b",
  connection: "USB 3.0 · Port 1-2",
  capacity: null,
};
if (demo && preview.get("device") === "loader") {
  Object.assign(exampleDevice, {
    name: "Rockchip USB 设备",
    chip: "RK3588",
    chipModel: "RK3588",
    mode: "loader",
    capacity: 31268536320,
  });
}
export type DemoTaskOptions = {
  label?: string;
  targetName?: string;
  archive?: boolean;
  embeddedLoader?: boolean;
  stages?: string[];
  bytesTotal?: number;
};
const demoHistory: (HistoryEntry & { label?: string })[] = [];
const operationStage = (kind: OperationRequest["kind"]) =>
  ({
    loader: "下载 Loader 到内存",
    backup: "读取设备数据",
    erase: "擦除分区",
    reboot: "重启设备",
    maskrom: "进入 Maskrom",
    flash: "写入固件",
    unpack: "解包固件",
  })[kind];
const handlers = new Set<(event: OperationEvent) => void>();
let demoJob: {
  id: string;
  timer: ReturnType<typeof setTimeout> | null;
  request: OperationRequest;
  started: number;
  options: DemoTaskOptions;
} | null = null;
function finishDemo(status: HistoryEntry["status"]) {
  if (!demoJob) return;
  const job = demoJob;
  if (job.timer) clearTimeout(job.timer);
  if (status === "completed" && (job.request.kind === "loader" || job.options.embeddedLoader)) {
    exampleDevice.name = "Rockchip USB 设备";
    exampleDevice.chip = "RK3588";
    exampleDevice.chipModel = "RK3588";
    exampleDevice.mode = "loader";
    exampleDevice.capacity = 31268536320;
  }
  if (status === "completed" && job.request.kind === "maskrom") {
    exampleDevice.name = "Rockchip USB 设备";
    exampleDevice.chip = "";
    exampleDevice.chipModel = null;
    exampleDevice.mode = "maskrom";
    exampleDevice.capacity = null;
  }
  demoHistory.unshift({
    id: job.id,
    device: job.options.targetName || exampleDevice.name,
    operation: job.request.kind,
    file: job.request.firmwarePath || job.request.outputPath,
    status,
    startedAt: new Date(job.started).toISOString(),
    durationMs: Date.now() - job.started,
    message:
      status === "completed"
        ? "任务完成"
        : status === "failed"
          ? "模拟 USB 连接中断，请检查数据线后重试"
          : "任务已停止",
    label: job.options.label,
  });
  demoJob = null;
}
export const api = {
  async queryDevice(deviceId: string, query: DeviceQuery): Promise<DeviceReport> {
    if (!native) throw new Error("设备查询需要桌面应用");
    return invoke("query_device", { deviceId, query });
  },
  async switchStorage(deviceId: string, storage: string): Promise<DeviceReport> {
    if (!native) throw new Error("存储切换需要桌面应用");
    return invoke("switch_storage", { deviceId, storage });
  },
  async inspectArchive(path: string): Promise<ArchiveInfo> {
    if (!native) throw new Error("压缩包检查需要桌面应用");
    return invoke("inspect_archive", { path });
  },
  async chooseDirectory(): Promise<string | null> {
    if (!native) return demo ? "/demo/unpacked" : null;
    return choosePath({ kind: "directory" });
  },
  async startUnpack(path: string, outputDir: string): Promise<string> {
    if (!native) throw new Error("固件解包需要桌面应用");
    return invoke("start_unpack", { request: { path, outputDir } });
  },
  async scan(refresh = false): Promise<DeviceInfo[]> {
    return native
      ? invoke("scan_devices", { refresh })
      : demo && preview.get("device") !== "none"
        ? [{ ...exampleDevice }]
        : [];
  },
  async inspect(path: string): Promise<FirmwareInfo> {
    if (native) return invoke("inspect_firmware", { path });
    if (demo)
      return {
        ...exampleFirmware,
        path,
        name: path.split(/[\\/]/).pop() || exampleFirmware.name,
      };
    throw new Error("请在桌面应用中选择本地固件");
  },
  async partitions(deviceId: string): Promise<PartitionInfo[]> {
    if (native) return invoke("read_partitions", { deviceId });
    if (!demo) throw new Error("分区读取需要桌面应用与已连接设备");
    return examplePartitions.map((p) => ({
      name: p.name,
      startSector: p.startSector || 0,
      sectors: p.size / 512,
      size: p.size,
    }));
  },
  async start(request: OperationRequest): Promise<string> {
    if (native) return invoke("start_operation", { request });
    return startDemoWorkflow(request);
  },
  async previewFlash(request: OperationRequest): Promise<FlashPreview> {
    return invoke("preview_flash", { request });
  },
  async cancel(jobId: string) {
    if (native) return invoke<void>("cancel_operation", { jobId });
    if (demoJob?.id === jobId) {
      finishDemo("cancelled");
      handlers.forEach((fn) =>
        fn({
          jobId,
          status: "cancelled",
          stage: "已停止",
          progress: null,
          message: "任务已停止",
          level: "warning",
          timestamp: new Date().toISOString(),
          bytesDone: null,
          bytesTotal: null,
        }),
      );
    }
  },
  async history(): Promise<HistoryEntry[]> {
    return native ? invoke("get_history") : [...demoHistory];
  },
  async runtime(): Promise<RuntimeInfo> {
    return native
      ? invoke("get_runtime_info")
      : {
          version: "0.1.0",
          platform: "浏览器",
          backend: demo ? "交互演示" : "界面预览",
        };
  },
  async checkAppUpdate(): Promise<AppUpdate | null> {
    requireDesktopUpdater();
    return invoke("check_app_update");
  },
  async downloadAppUpdate(version: string, report: (progress: AppUpdateProgress) => void): Promise<string> {
    requireDesktopUpdater();
    const onProgress = new Channel(report);
    try {
      return await invoke<string>("download_app_update", { version, onProgress });
    } finally {
      // Late progress must not overwrite the completed state or a subsequent retry.
      onProgress.onmessage = () => {};
    }
  },
  async openAppUpdate(version: string): Promise<void> {
    requireDesktopUpdater();
    return invoke("open_app_update", { version });
  },
  async installAppUpdate(version: string): Promise<"busy" | "started"> {
    requireDesktopUpdater();
    return invoke("install_app_update", { version });
  },
  async openAppReleases(): Promise<void> {
    requireDesktopUpdater();
    return invoke("open_app_releases");
  },
  mcpStatus: () => invoke<McpStatus>("mcp_status"),
  saveMcpSettings: (draft: McpSettingsDraft) =>
    invoke<McpStatus>("save_mcp_settings", { ...draft }),
  subscribeMcpJob: (fn: (event: OperationEvent) => void) =>
    listen<OperationEvent>("mcp-operation-event", (event) => fn(event.payload)),
  subscribeMcpStorage: (fn: (state: McpStorageState) => void) =>
    listen<McpStorageState>("mcp-storage-state", (event) => fn(event.payload)),
  async subscribe(fn: (event: OperationEvent) => void) {
    if (native)
      return listen<OperationEvent>("operation-event", (e) => fn(e.payload));
    handlers.add(fn);
    return () => {
      handlers.delete(fn);
    };
  },
  async chooseFile(loader = false): Promise<string | null> {
    if (!native) return null;
    return choosePath({ kind: loader ? "loader" : "open" });
  },
  async chooseSave(defaultPath: string): Promise<string | null> {
    return native
      ? choosePath({ kind: "save", name: defaultPath, log: false })
      : demo
        ? `/demo/${defaultPath}`
        : null;
  },
  async exportLogs(contents: string) {
    if (native) {
      const path = await choosePath({
        kind: "save",
        name: `rkdevtool-next-${new Date().toISOString().slice(0, 10)}.log`,
        log: true,
      });
      if (path) await invoke("export_logs", { path, contents });
    } else {
      const url = URL.createObjectURL(
        new Blob([contents], { type: "text/plain;charset=utf-8" }),
      );
      const a = document.createElement("a");
      a.href = url;
      a.download = "rkdevtool-next.log";
      a.click();
      URL.revokeObjectURL(url);
    }
  },
};

// UI-only task options never cross the native IPC boundary.
export async function startDemoWorkflow(
  request: OperationRequest,
  options: DemoTaskOptions = {},
): Promise<string> {
  if (!demo) throw new Error("USB 烧录只能在桌面应用中进行");
  if (demoJob) throw new Error("已有任务正在执行");
  const id = `demo-${Date.now()}`;
  demoJob = { id, timer: null, request, options, started: Date.now() };
  let n = 0;
  const tick = () => {
    if (!demoJob || demoJob.id !== id) return;
    const short = ["loader", "reboot", "maskrom"].includes(request.kind);
    n += short ? 50 : 4;
    const failed =
      request.kind === "flash" && preview.get("result") === "failed" && n >= 52;
    const done = n >= 100 || failed;
    const stage = failed
      ? "连接中断"
      : n >= 100
        ? "完成"
        : options.stages?.length
          ? options.stages[
              Math.min(
                Math.floor((n / 100) * options.stages.length),
                options.stages.length - 1,
              )
            ]
          : request.kind !== "flash"
            ? operationStage(request.kind)
            : options.embeddedLoader && n < 24
              ? "加载内置 Loader 并等待重连"
            : n < (options.archive ? 28 : 8)
              ? options.archive
                ? "解压镜像"
                : "准备写入"
              : "写入固件";
    const bytesTotal =
      request.kind === "loader"
        ? 307200
        : request.kind === "reboot" || request.kind === "maskrom"
          ? null
          : options.bytesTotal ?? (request.sectors
            ? request.sectors * 512
            : exampleFirmware.expandedSize ?? exampleFirmware.size);
    const event: OperationEvent = {
      jobId: id,
      status: failed ? "failed" : done ? "completed" : "running",
      stage,
      progress: Math.min(n, 100),
      message: failed
        ? "模拟 USB 连接中断。请检查数据线和供电，重新连接后重试。"
        : done
          ? "任务完成"
          : stage,
      level: failed ? "error" : done ? "success" : "info",
      timestamp: new Date().toISOString(),
      bytesDone:
        bytesTotal === null
          ? null
          : Math.round(bytesTotal * Math.min(n / 100, 1)),
      bytesTotal,
    };
    if (done) finishDemo(failed ? "failed" : "completed");
    handlers.forEach((fn) => fn(event));
    if (!done && demoJob) demoJob.timer = setTimeout(tick, short ? 180 : 240);
  };
  demoJob.timer = setTimeout(tick, 150);
  return id;
}
