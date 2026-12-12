import { useCallback, useRef, useState } from "react";
import { api } from "./bridge";
import { deviceKey } from "./device-display";
import type { DeviceInfo } from "./types";

type ScanHandlers = {
  deviceWorkBusy: () => boolean;
  report: (message: string, level?: "error") => void;
  fail: (message: string) => void;
};

export function useDeviceScanner() {
  const [devices, setDevices] = useState<DeviceInfo[]>([]);
  const [scanning, setScanning] = useState(false);
  const currentDeviceKey = useRef("");
  const targetRevision = useRef(0);
  const scanInFlight = useRef<Promise<void> | null>(null);
  const manualScanRequested = useRef(false);
  const generation = useRef(0);
  const lastScanError = useRef("");

  // Device actions wait for the enumeration already in flight, but must not
  // consume results produced during a stale device/storage epoch.
  const invalidateScan = useCallback(() => {
    generation.current += 1;
    return scanInFlight.current;
  }, []);

  const scan = useCallback(async (manual: boolean, { deviceWorkBusy, report, fail }: ScanHandlers) => {
    if (deviceWorkBusy()) return;
    if (manual) {
      if (manualScanRequested.current) return;
      manualScanRequested.current = true;
      setScanning(true);
    } else if (manualScanRequested.current || scanInFlight.current) return;
    try {
      // A refresh requested during polling must still bypass the native cache.
      if (manual) await scanInFlight.current;
      if (deviceWorkBusy()) return;
      const revision = generation.current;
      const attempt = (async () => {
        try {
          const found = await api.scan(manual);
          if (revision !== generation.current || deviceWorkBusy()) return;
          lastScanError.current = "";
          const key = deviceKey(found.length === 1 ? found[0] : null);
          if (currentDeviceKey.current !== key) targetRevision.current += 1;
          currentDeviceKey.current = key;
          setDevices(found);
          if (manual)
            report(found.length ? "发现 " + found.length + " 台设备" : "未发现设备，请检查 USB 连接与设备模式");
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error);
          // Gate contention is a deferred scan, not a failed USB enumeration.
          if (message.trim() === "设备任务运行中，扫描已暂停") return;
          if (revision !== generation.current || deviceWorkBusy()) {
            report(message, "error");
            return;
          }
          if (manual || message !== lastScanError.current) fail(message);
          lastScanError.current = message;
        }
      })().finally(() => { scanInFlight.current = null; });
      scanInFlight.current = attempt;
      await attempt;
    } finally {
      if (manual) {
        manualScanRequested.current = false;
        setScanning(false);
      }
    }
  }, []);

  return { devices, scanning, currentDeviceKey, targetRevision, scanInFlight, manualScanRequested, invalidateScan, scan };
}
