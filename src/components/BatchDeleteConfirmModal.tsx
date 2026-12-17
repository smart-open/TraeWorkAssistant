import { Modal } from './ui';
import { ShieldAlert } from 'lucide-react';

/**
 * 批量删除二次确认：显示实际选中条目，失败项不会在确认后被静默吞掉。
 * warnDeviceBinding（移植 main a64f0157 审查问题8，对齐单删弹框口径）：
 * 展示服务端绑定警示条（Trae 账号删除场景；Buddy/Qoder/CodeArts 无设备绑定
 * 语义不展示——批量删除弹窗为多平台复用组件，此前无条件渲染 Trae 警示条，
 * 对无绑定语义的平台是误导文案）。
 */
export default function BatchDeleteConfirmModal({
  open,
  names,
  busy = false,
  warnDeviceBinding = false,
  onClose,
  onConfirm,
}: {
  open: boolean;
  names: string[];
  busy?: boolean;
  /** 展示服务端绑定警示条（Trae 账号删除场景；其他平台无设备绑定语义不展示） */
  warnDeviceBinding?: boolean;
  onClose: () => void;
  onConfirm: () => void;
}) {
  return (
    <Modal
      open={open}
      onClose={() => {
        if (!busy) onClose();
      }}
      title="批量删除账号"
      widthClass="max-w-md"
      bodyClass="max-h-[50vh] overflow-y-auto"
      footer={
        <>
          <button type="button" className="btn-outline" onClick={onClose} disabled={busy}>取消</button>
          <button
            type="button"
            className="btn-primary !bg-rose-600 hover:!bg-rose-500 disabled:cursor-not-allowed disabled:opacity-60"
            onClick={onConfirm}
            disabled={busy}
          >
            {busy ? '删除中…' : `确认删除 ${names.length} 个`}
          </button>
        </>
      }
    >
      <div className="space-y-2 text-sm">
        <p>即将删除已选择的 {names.length} 个账号，操作不可撤销。</p>
        <ul className="space-y-1 text-xs text-slate-500 dark:text-slate-400">
          {names.slice(0, 20).map((name, index) => (
            <li key={`${name}-${index}`} className="truncate">· {name}</li>
          ))}
          {names.length > 20 && <li>……以及另外 {names.length - 20} 个账号</li>}
        </ul>
        {/* issue #270 同口径：与单账号删除确认弹框对齐，批量删除更可能集中占用绑定配额 */}
        {warnDeviceBinding && (
          <div className="flex items-start gap-1.5 rounded-md border border-amber-200 bg-amber-50 p-2 text-xs text-amber-700 dark:border-amber-700/50 dark:bg-amber-900/20 dark:text-amber-300">
            <ShieldAlert size={13} className="mt-0.5 shrink-0" />
            <span>
              删除仅移除本地账号与设备映射，不会解除 Trae 服务端的账号-设备绑定。若被删账号占用设备的绑定配额，请先在
              Trae 客户端解绑后再删除（设备绑定数达服务端上限会导致该设备上全部账号无法使用）。
            </span>
          </div>
        )}
      </div>
    </Modal>
  );
}
