import { useCallback, useEffect, useRef, useState } from "react";
import { api, native } from "./bridge";
import type { AppUpdate, AppUpdateProgress } from "./types";

type DownloadedUpdate = { update: AppUpdate; path: string };
type ReadyUpdate = DownloadedUpdate & {
  status: "ready";
  opened?: boolean;
  openError?: string;
  installError?: string;
  installDeferred?: "busy" | "attempted";
};

type UpdateState =
  | { status: "idle" | "checking" | "current" }
  | { status: "checkFailed"; error: string }
  | { status: "available"; update: AppUpdate; error?: string }
  | { status: "downloading"; update: AppUpdate; progress: AppUpdateProgress }
  | ReadyUpdate
  | (DownloadedUpdate & { status: "opening" | "installing" | "restarting" });

const errorText = (error: unknown) => error instanceof Error ? error.message : String(error);
const automaticAttemptKey = (version: string) => `rkdevtool-next:auto-install:${version}`;
const BUSY_RETRY_DELAY = 15_000;

function applying(state: UpdateState) {
  return state.status === "opening" || state.status === "installing" || state.status === "restarting";
}

export function useAppUpdate({ autoDownload, autoInstall, autoBlocked, canApply, autoWait }: {
  autoDownload: boolean;
  autoInstall: boolean;
  autoBlocked: boolean;
  canApply: () => boolean;
  autoWait: () => number;
}) {
  const [state, setState] = useState<UpdateState>({ status: "idle" });
  const [releaseLink, setReleaseLink] = useState<{ opening: boolean; error?: string }>({ opening: false });
  const current = useRef(state);
  const releaseOpening = useRef(false);
  const options = useRef({ autoDownload, autoInstall, autoBlocked, canApply, autoWait });
  options.current = { autoDownload, autoInstall, autoBlocked, canApply, autoWait };
  const retryAt = useRef(0);

  const isApplying = () => applying(current.current) || releaseOpening.current;
  const isInstalling = useCallback(() => (
    current.current.status === "installing" || current.current.status === "restarting"
  ), []);

  const transition = useCallback((next: UpdateState) => {
    // Reserve the command synchronously, before another click or the startup effect.
    current.current = next;
    setState(next);
  }, []);

  const download = useCallback(async () => {
    const active = current.current;
    if (releaseOpening.current ||
      (active.status !== "available" && !(active.status === "ready" && active.openError))) return;
    const { update } = active;
    transition({ status: "downloading", update, progress: { downloaded: 0, total: null } });
    try {
      const path = await api.downloadAppUpdate(update.version, (progress) => {
        transition({ status: "downloading", update, progress });
      });
      transition({ status: "ready", update, path });
    } catch (error) {
      transition({ status: "available", update, error: errorText(error) });
    }
  }, [transition]);

  const check = useCallback(async () => {
    const active = current.current;
    if (releaseOpening.current || applying(active) ||
      active.status === "checking" || active.status === "downloading") return;
    transition({ status: "checking" });
    try {
      const update = await api.checkAppUpdate();
      if (!update) {
        transition({ status: "current" });
        return;
      }
      transition({ status: "available", update });
      if (options.current.autoDownload) await download();
    } catch (error) {
      transition({ status: "checkFailed", error: errorText(error) });
    }
  }, [download, transition]);

  useEffect(() => {
    if (!native || !autoDownload) return;
    // Defer the desktop-only check. StrictMode's first effect is cleaned up before it runs.
    const timer = window.setTimeout(() => {
      if (current.current.status === "available") {
        void download();
      } else if (current.current.status !== "ready") {
        void check();
      }
    }, 0);
    return () => window.clearTimeout(timer);
  }, [autoDownload, check, download]);

  const open = async () => {
    const active = current.current;
    if (active.status !== "ready" || releaseOpening.current || !options.current.canApply()) return;
    const { update, path } = active;
    transition({ status: "opening", update, path });
    try {
      await api.openAppUpdate(update.version);
      transition({ ...active, opened: true, openError: undefined });
    } catch (error) {
      transition({ ...active, opened: false, openError: errorText(error) });
    }
  };

  const openReleases = async () => {
    const active = current.current;
    if (releaseOpening.current || applying(active) ||
      active.status === "checking" || active.status === "downloading") return;
    releaseOpening.current = true;
    setReleaseLink({ opening: true });
    try {
      await api.openAppReleases();
      setReleaseLink({ opening: false });
    } catch (error) {
      setReleaseLink({ opening: false, error: errorText(error) });
    } finally {
      releaseOpening.current = false;
    }
  };

  const install = useCallback(async (automatic = false) => {
    const active = current.current;
    if (!native || active.status !== "ready" || !active.update.canInstall || releaseOpening.current ||
      !options.current.canApply()) return;
    const { update, path } = active;
    const attemptKey = automaticAttemptKey(update.version);
    if (automatic) {
      if (!options.current.autoInstall || options.current.autoBlocked || options.current.autoWait() > 0 ||
        active.opened || active.openError || active.installError) return;
      try {
        if (localStorage.getItem(attemptKey) !== null) {
          transition({ ...active, installDeferred: "attempted" });
          return;
        }
        // Record before native code can prompt or exit. Only a confirmed busy result clears it.
        localStorage.setItem(attemptKey, "1");
      } catch {
        transition({ ...active, installError: "无法保存自动安装记录，请手动安装。" });
        return;
      }
    }
    transition({ status: "installing", update, path });
    try {
      const result = await api.installAppUpdate(update.version);
      if (result === "busy") {
        if (automatic) {
          try { localStorage.removeItem(attemptKey); } catch {
            transition({ ...active, installError: "无法清除自动安装记录，请手动重试。" });
            return;
          }
          retryAt.current = Date.now() + BUSY_RETRY_DELAY;
        }
        transition({ ...active, installDeferred: "busy", installError: undefined });
      } else if (result === "started") {
        transition({ status: "restarting", update, path });
      } else {
        transition({ ...active, installError: "应用未开始安装，请手动重试。" });
      }
    } catch (error) {
      transition({ ...active, installError: errorText(error) });
    }
  }, [transition]);

  useEffect(() => {
    if (!native || !autoInstall || autoBlocked || releaseLink.opening ||
      state.status !== "ready" || !state.update.canInstall || state.opened || state.openError ||
      state.installError || state.installDeferred === "attempted") return;
    let timer: number;
    const attempt = () => {
      const wait = Math.max(retryAt.current - Date.now(), options.current.autoWait());
      if (wait > 0) timer = window.setTimeout(attempt, wait);
      else void install(true);
    };
    timer = window.setTimeout(attempt, 1_500);
    return () => window.clearTimeout(timer);
  }, [autoInstall, autoBlocked, releaseLink.opening, state, install]);

  const commandBusy = releaseLink.opening || applying(state) ||
    state.status === "checking" || state.status === "downloading";
  return { state, check, download, open, openReleases, releaseLink, install, commandBusy, isApplying, isInstalling };
}

export type AppUpdater = ReturnType<typeof useAppUpdate>;
