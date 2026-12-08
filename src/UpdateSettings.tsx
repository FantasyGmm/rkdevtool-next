import { ArrowDownToLine, ExternalLink, FolderOpen, RefreshCw, RotateCw } from "lucide-react";
import { native } from "./bridge";
import type { AppUpdater } from "./useAppUpdate";

function updateMessage(state: AppUpdater["state"], percent: number | undefined) {
  switch (state.status) {
    case "checking": return "正在检查更新…";
    case "current": return "当前已是最新版本。";
    case "available": return `发现新版本 ${state.update.version}。`;
    case "downloading":
      return percent === 100
        ? `版本 ${state.update.version} 下载完成，正在进行 SHA-256 校验…`
        : `正在下载版本 ${state.update.version}…`;
    case "ready":
      if (state.openError) return state.update.revealOnly ? "未能打开下载目录。" : "未能打开安装包。";
      if (state.opened) return state.update.revealOnly ? "已打开下载目录。" : "已打开安装包，请按系统提示完成安装。";
      if (state.installDeferred === "busy" && !state.installError) return "上次尝试时有任务正在进行，空闲后可安装。";
      if (state.installDeferred === "attempted" && !state.installError) return "此版本已尝试自动安装，可手动重试。";
      return `版本 ${state.update.version} 已下载并通过 SHA-256 校验。`;
    case "opening": return "正在校验下载文件，校验通过后打开…";
    case "installing": return "正在准备安装更新…";
    case "restarting": return "已启动安装，即将退出并重启…";
    default: return "";
  }
}

export function UpdateSettings({
  currentVersion, autoDownload, changeAutoDownload, autoInstall, changeAutoInstall,
  updater, disabled, applyBlockedReason, installBlockedReason, runUpdateAction,
}: {
  currentVersion: string;
  autoDownload: boolean;
  changeAutoDownload: (value: boolean) => void;
  autoInstall: boolean;
  changeAutoInstall: (value: boolean) => void;
  updater: AppUpdater;
  disabled: boolean;
  applyBlockedReason: string | null;
  installBlockedReason: string | null;
  runUpdateAction: (action: () => Promise<void>) => void;
}) {
  const { state, check, download, open, install, openReleases, releaseLink, commandBusy } = updater;
  const checking = state.status === "checking";
  const ready = state.status === "ready" ? state : null;
  const downloaded = ready || (state.status === "opening" || state.status === "installing" ||
    state.status === "restarting" ? state : null);
  const manualFallback = !!ready && (!ready.update.canInstall ||
    !!ready.installError || ready.installDeferred === "attempted");
  const blockedReason = ready?.update.canInstall ? installBlockedReason : applyBlockedReason;
  const progress = state.status === "downloading" ? state.progress : null;
  const percent = progress?.total
    ? Math.min(100, Math.floor(progress.downloaded * 100 / progress.total))
    : undefined;
  const message = updateMessage(state, percent);
  const error = state.status === "checkFailed" || state.status === "available"
    ? state.error : ready?.openError || ready?.installError;
  const actionsDisabled = disabled || commandBusy;

  return (
    <section className="settings-group update-settings" aria-labelledby="update-settings-title">
      <div className="update-heading">
        <div>
          <h3 id="update-settings-title">应用更新</h3>
          <p>当前版本 {currentVersion}</p>
        </div>
        {native && (
          <button className="button secondary" disabled={actionsDisabled} onClick={() => runUpdateAction(check)}>
            <RefreshCw size={14} className={checking ? "spin" : undefined} />
            {state.status === "checkFailed" ? "重新检查" : "检查更新"}
          </button>
        )}
      </div>
      {!native ? (
        <p className="update-note">应用更新仅在桌面版可用。</p>
      ) : (
        <>
          <label className="settings-checkbox">
            <input
              type="checkbox"
              checked={autoDownload}
              disabled={disabled}
              onChange={(event) => changeAutoDownload(event.target.checked)}
              aria-labelledby="automatic-update-label"
              aria-describedby="automatic-update-help"
            />
            <span>
              <strong id="automatic-update-label">启动时自动检查并下载更新</strong>
              <small id="automatic-update-help">从 GitHub 下载更新并进行 SHA-256 校验。</small>
            </span>
          </label>
          <label className="settings-checkbox">
            <input
              type="checkbox"
              checked={autoInstall}
              disabled={disabled}
              onChange={(event) => changeAutoInstall(event.target.checked)}
              aria-labelledby="automatic-install-label"
              aria-describedby="automatic-install-help"
            />
            <span>
              <strong id="automatic-install-label">空闲时自动安装并重启</strong>
              <small id="automatic-install-help">保存后生效。仅安装已校验且支持自动安装的更新；有操作或未保存的工作时会等待。</small>
            </span>
          </label>
          <div className="update-status" role="status">{message}</div>
          {error && <p className="field-error" role="alert">{error}</p>}
          {state.status === "available" && <p className="update-note">下载文件：{state.update.filename}</p>}
          {progress && percent !== 100 && (
            <div className="update-progress">
              <progress aria-label="更新下载进度" max={100} value={percent} />
              <span>{percent !== undefined ? `${percent}%` : `${(progress.downloaded / 1024 ** 2).toFixed(1)} MiB`}</span>
            </div>
          )}
          {downloaded && (
            <>
              <p className="update-note">下载位置：<code className="update-path">{downloaded.path}</code></p>
              {downloaded.update.revealOnly && manualFallback &&
                <p className="update-note">在下载目录找到新版 AppImage，再手动替换旧版。</p>}
            </>
          )}
          {ready && blockedReason && (
            <p className="update-note" id="update-apply-blocked">{blockedReason}</p>
          )}
          <div className="update-actions">
            {state.status === "available" && (
              <button className="button primary" disabled={actionsDisabled} onClick={() => runUpdateAction(download)}>
                <ArrowDownToLine size={15} /> {state.error ? "重试下载" : "下载更新"}
              </button>
            )}
            {ready?.update.canInstall && (
              <button className="button primary" disabled={actionsDisabled || !!installBlockedReason}
                onClick={() => runUpdateAction(install)}
                aria-describedby={installBlockedReason ? "update-apply-blocked" : undefined}>
                <RotateCw size={15} /> 安装并重启
              </button>
            )}
            {ready && manualFallback && (
              <button className={ready.update.canInstall ? "button secondary" : "button primary"}
                disabled={actionsDisabled || !!applyBlockedReason} onClick={() => runUpdateAction(open)}
                aria-describedby={applyBlockedReason ? "update-apply-blocked" : undefined}>
                {ready.update.revealOnly ? <FolderOpen size={15} /> : <ExternalLink size={15} />}
                {ready.update.revealOnly ? "打开下载目录" : "打开安装包"}
              </button>
            )}
            {ready?.openError && (
              <button className="button secondary" disabled={actionsDisabled} onClick={() => runUpdateAction(download)}>重新下载</button>
            )}
            <button className="text-button" disabled={actionsDisabled}
              onClick={() => runUpdateAction(openReleases)}>
              <ExternalLink size={15} />
              {releaseLink.opening ? "正在打开…" : "GitHub 发布页"}
            </button>
          </div>
          {releaseLink.error && <p className="field-error" role="alert">{releaseLink.error}</p>}
        </>
      )}
    </section>
  );
}
