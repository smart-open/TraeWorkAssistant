import { useState } from 'react';
import { Trash2 } from 'lucide-react';
import { Modal } from './ui';
import { api } from '../lib/tauri';
import { useAppStore } from '../store';

export type SessionsClearScope = 'trae' | 'buddy' | 'buddy-ai' | 'qoder' | 'codearts';

const SCOPE_LABEL: Record<SessionsClearScope, string> = {
  trae: 'Trae',
  buddy: 'Buddy',
  'buddy-ai': 'BuddyAI 国际版',
  qoder: 'Qoder',
  codearts: 'CodeArts',
};

function fmtLocalDate(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
}

/** 各板块看板「会话明细」清理按钮：打开弹框后可删除指定日期前的明细或清空全部 */
export default function SessionsClearButton({
  scope,
  onCleared,
}: {
  scope: SessionsClearScope;
  /** 清理成功后回调（调用方刷新列表/重置页码） */
  onCleared: () => void;
}) {
  const pushToast = useAppStore((s) => s.pushToast);
  const [open, setOpen] = useState(false);
  const [before, setBefore] = useState(() =>
    fmtLocalDate(new Date(Date.now() - 86400_000)),
  );
  const [busy, setBusy] = useState(false);
  const [confirmAll, setConfirmAll] = useState(false);
  const label = SCOPE_LABEL[scope];

  const close = () => {
    if (busy) return;
    setOpen(false);
    setConfirmAll(false);
  };

  const run = async (date: string | null) => {
    if (busy) return;
    setBusy(true);
    try {
      const n = await api.sessions.clearDetail(scope, date);
      pushToast(
        'success',
        date
          ? `已删除 ${label} ${date} 之前的 ${n.toLocaleString()} 条会话明细`
          : `已清空 ${label} 的 ${n.toLocaleString()} 条会话明细`,
      );
      setOpen(false);
      setConfirmAll(false);
      onCleared();
    } catch (err) {
      pushToast('error', `清理明细失败：${String(err).slice(0, 160)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <button
        className="btn-outline !py-1 !text-xs"
        title={`清理 ${label} 本地会话明细缓存（删除指定日期前或清空全部）`}
        onClick={() => {
          setOpen(true);
          setConfirmAll(false);
        }}
      >
        <Trash2 size={13} /> 清理明细
      </button>
      <Modal
        open={open}
        onClose={close}
        title={`清理 ${label} 会话明细`}
        footer={
          <>
            <button className="btn-ghost" onClick={close} disabled={busy}>
              取消
            </button>
            <button
              className="btn-outline"
              disabled={busy || !before}
              onClick={() => void run(before)}
            >
              {busy ? '清理中…' : `删除 ${before || '该日期'} 前明细`}
            </button>
            <button
              className={confirmAll ? 'btn-danger' : 'btn-primary !bg-rose-600 hover:!bg-rose-500'}
              disabled={busy}
              onClick={() => {
                if (!confirmAll) {
                  setConfirmAll(true);
                  return;
                }
                void run(null);
              }}
            >
              {confirmAll ? '再次点击确认清空全部' : '清空全部明细'}
            </button>
          </>
        }
      >
        <div className="space-y-3 text-xs leading-relaxed">
          <p className="text-slate-500 dark:text-slate-400">
            仅删除本机缓存的会话明细记录，<span className="font-medium text-slate-700 dark:text-slate-200">不会删除官网数据</span>；
            之后正常刷新/同步时，新拉取到的明细会重新写入。
          </p>
          {scope === 'codearts' && (
            <p className="rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-amber-700 dark:border-amber-900/50 dark:bg-amber-950/30 dark:text-amber-300">
              注意：CodeArts 会话明细来自官网每日用量落库表，清理会同时减少该平台积分统计 / Token 统计的官网源数据，也
              可在「会话明细」页重新同步官方用量补回。
            </p>
          )}
          <div>
            <label className="label">删除此日期之前的明细（不含该日期当天）</label>
            <input
              type="date"
              className="input !w-44 !py-1.5 !text-xs"
              value={before}
              onChange={(e) => setBefore(e.target.value)}
            />
          </div>
        </div>
      </Modal>
    </>
  );
}
