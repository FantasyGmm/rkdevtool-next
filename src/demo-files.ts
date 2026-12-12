import { examplePackage } from "./bridge";
import type { FirmwareInfo } from "./types";

export type ArchiveEntry = { name: string; size: number; info?: FirmwareInfo };
export type ArchiveSelection = {
  path: string;
  name: string;
  size: number;
  kind: "stream" | "container";
  entries: ArchiveEntry[];
  selected: string | null;
  sample: boolean;
};
export type PickedFile = {
  path: string;
  name: string;
  size: number;
  info?: FirmwareInfo;
  archive?: ArchiveSelection;
};

const raw = (path: string, bytes: number): FirmwareInfo => ({
  path,
  name: path.split("/").pop()!,
  size: bytes,
  kind: "raw",
  hasEmbeddedLoader: false,
  model: null,
  manufacturer: null,
  partitions: [],
  warnings: [],
});
const sparse: FirmwareInfo = {
  ...raw("/demo/android-sparse.img", 943718400),
  kind: "sparse",
  expandedSize: 2147483648,
};
export const loaderSample: PickedFile = {
  path: "/demo/MiniLoaderAll.bin",
  name: "MiniLoaderAll.bin",
  size: 307200,
};
export const firmwareSamples: PickedFile[] = [
  {
    path: "/demo/debian.img",
    name: "debian.img",
    size: 4294967296,
    info: raw("/demo/debian.img", 4294967296),
  },
  {
    path: sparse.path,
    name: sparse.name,
    size: sparse.size,
    info: sparse,
  },
  {
    path: "/demo/update.img",
    name: "update.img",
    size: 3875536896,
    info: {
      ...examplePackage,
      path: "/demo/update.img",
      name: "update.img",
      kind: "rkfw",
      hasEmbeddedLoader: true,
    },
  },
  {
    path: "/demo/debian.img.xz",
    name: "debian.img.xz",
    size: 1258291200,
    archive: {
      path: "/demo/debian.img.xz",
      name: "debian.img.xz",
      size: 1258291200,
      kind: "stream",
      entries: [{ name: "debian.img", size: 4294967296 }],
      selected: "debian.img",
      sample: true,
    },
  },
  {
    path: "/demo/board-images.zip",
    name: "board-images.zip",
    size: 1610612736,
    archive: {
      path: "/demo/board-images.zip",
      name: "board-images.zip",
      size: 1610612736,
      kind: "container",
      entries: [
        { name: "images/debian.img", size: 4294967296 },
        { name: "images/recovery.img", size: 100663296 },
        { name: "images/android-sparse.img", size: sparse.size, info: sparse },
        { name: "images/update.img", size: examplePackage.size, info: examplePackage },
        { name: "README.txt", size: 2048 },
        { name: "checksums.sha256", size: 256 },
      ],
      selected: null,
      sample: true,
    },
  },
];

export const isArchive = (path: string) =>
  /\.(xz|gz|bz2|zip|7z|tar|tgz|tbz2|txz|zst|zstd|lz4|lzma|rar)$/i.test(path);
export const imageFromArchive = (archive: ArchiveSelection, name: string) => {
  const entry = archive.entries.find((item) => item.name === name);
  if (!entry || !/\.img$/i.test(entry.name)) return null;
  const path = `${archive.path} › ${entry.name}`;
  return entry.info ? { ...entry.info, path, name: entry.name } : raw(path, entry.size);
};
