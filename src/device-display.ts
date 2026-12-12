import type { DeviceInfo } from "./types";

export const modeLabel = (mode: DeviceInfo["mode"]) =>
  mode === "maskrom" ? "Maskrom" : mode === "loader" ? "Loader" : "未知模式";

export const deviceDisplayName = (device: DeviceInfo | null) => {
  const model = device?.mode === "loader" ? device.chipModel?.trim() : null;
  return model ? "Rockchip " + model : device?.name;
};

export const deviceKey = (device: DeviceInfo | null) =>
  device ? JSON.stringify([device.id, device.mode, device.connection, device.capacity]) : "";
