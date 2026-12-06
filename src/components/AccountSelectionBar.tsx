import { Download, ListChecks, Trash2, X } from 'lucide-react';

/** 账号多选操作条：只在有选中项时显示，避免干扰默认全量操作。 */
export default function AccountSelectionBar({
  selectedCount,
  visibleCount,
  busy = false,
  onSelectAll,
  onClear,
  onExport,
  onDelete,
}: {
  selectedCount: number;
  visibleCount: number;
  busy?: boolean;
  onSelectAll: () => void;
  onClear: () => void;
  onExport: () => void;
  onDelete: () => void;
}) {
  if (selectedCount === 0) return null;

  return (
    <div
      className="mb-3 flex flex-wrap items-center gap-2 rounded-lg border border-sky-200 bg-sky-50 px-3 py-2 text-sm text-sky-800 dark:border-sky-500/30 dark:bg-sky-500/10 dark:text-sky-200"
      role="status"
      aria-live="polite"
    >
      <span className="inline-flex items-center gap-1.5 font-medium">
        <ListChecks size={16} aria-hidden="true" />
        已选择 {selectedCount} 个账号
      </span>
      {visibleCount > selectedCount && (
        <button
          type="button"
          className="btn-outline px-2 py-1"
          onClick={onSelectAll}
          disabled={busy}
          aria-label={`选择当前列表全部 ${visibleCount} 个账号`}
        >
          选择当前列表 ({visibleCount})
        </button>
      )}
      <button
        type="button"
        className="btn-ghost px-2 py-1"
        onClick={onClear}
        disabled={busy}
        aria-label="取消选择所有账号"
      >
        <X size={14} aria-hidden="true" /> 取消选择
      </button>
      <span className="ml-auto flex flex-wrap items-center gap-2">
        <button
          type="button"
          className="btn-outline px-2 py-1"
          onClick={onExport}
          disabled={busy}
          aria-label={`导出已选择的 ${selectedCount} 个账号`}
        >
          <Download size={14} aria-hidden="true" /> 导出所选
        </button>
        <button
          type="button"
          className="btn-primary !bg-rose-600 px-2 py-1 hover:!bg-rose-500 disabled:cursor-not-allowed disabled:opacity-60"
          onClick={onDelete}
          disabled={busy}
          aria-label={`批量删除已选择的 ${selectedCount} 个账号`}
        >
          <Trash2 size={14} aria-hidden="true" /> 批量删除
        </button>
      </span>
    </div>
  );
}
