import { ArrowRight, Cpu, TriangleAlert } from "lucide-react";
import type { DemoTaskOptions } from "./bridge";
import { deviceDisplayName, modeLabel } from "./device-display";
import { Modal } from "./Modal";
import type { DeviceInfo, FlashPreview, OperationRequest } from "./types";

export type ConfirmationDraft = {
  request: OperationRequest;
  allowMaskrom?: boolean;
  label: string;
  detail: string;
  file: string | null;
  options?: DemoTaskOptions;
  warnings?: string[];
};

export type Pending = ConfirmationDraft & { target: DeviceInfo; targetRevision: number; plan?: FlashPreview };

const fileLabel = (path: string) =>
  path.split(" › ").map((part) => part.split(/[\\/]/).pop() || part).join(" › ");

export function OperationConfirmation({ pending, canConfirm, close, confirm }: {
  pending: Pending;
  canConfirm: boolean;
  close: () => void;
  confirm: () => void;
}) {
  const erase = pending.request.kind === "erase";
  return (
    <Modal
      title={pending.label + "？"}
      close={close}
      footer={
        <>
          <button className="button secondary" onClick={close}>取消</button>
          <button className={"button " + (erase ? "danger" : "primary")}
            disabled={!canConfirm} onClick={confirm}>
            确认{pending.label} <ArrowRight size={15} />
          </button>
        </>
      }
    >
      <div className="confirm-target">
        <Cpu size={25} />
        <div>
          <strong>{deviceDisplayName(pending.target)}</strong>
          <small>{pending.target.connection}</small>
        </div>
        <span className="mode-badge">{modeLabel(pending.target.mode)}</span>
      </div>
      <dl className="confirm-details">
        {pending.file && (
          <div>
            <dt>文件</dt>
            <dd className="break-path" title={pending.file}>{fileLabel(pending.file)}</dd>
          </div>
        )}
        {pending.plan ? (
          <div>
            <dt>写入计划</dt>
            <dd className="confirm-plan" tabIndex={0}>{pending.plan.summary}</dd>
          </div>
        ) : (
          <div>
            <dt>范围</dt>
            <dd className="confirm-scope">{pending.detail}</dd>
          </div>
        )}
      </dl>
      {!canConfirm && <p className="field-error" role="status">目标设备状态已变化，请取消并重新确认。</p>}
      {pending.request.kind === "flash" && <p className="confirm-options">
        {pending.request.reboot ? "完成后重启" : "完成后保持连接"}
      </p>}
      {pending.warnings?.map((warning, i) => <p className="field-error" key={i}>{warning}</p>)}
      <div className="confirm-warning">
        <TriangleAlert size={17} />
        <p>目标范围内的数据将被{erase ? "擦除" : "覆盖"}，此操作无法撤销。</p>
      </div>
    </Modal>
  );
}
