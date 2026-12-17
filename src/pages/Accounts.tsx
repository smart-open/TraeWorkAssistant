import { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Download,
  Eye,
  Globe,
  HelpCircle,
  Loader2,
  Pencil,
  Plus,
  RefreshCw,
  ShieldAlert,
  Snowflake,
  Tag,
  Tags,
  Trash2,
  Upload,
  Zap,
} from 'lucide-react';
import PageHeader from '../components/PageHeader';
import AccountSelectionBar from '../components/AccountSelectionBar';
import BatchDeleteConfirmModal from '../components/BatchDeleteConfirmModal';
import { Badge, EmptyState, Modal } from '../components/ui';
import { useAppStore } from '../store';
import { api } from '../lib/tauri';
import { withMinDelay } from '../lib/delay';
import { runBatch } from '../lib/batch';
import { copyText } from '../lib/clipboard';
import type { AccountView, DeviceBindingStat, ImportPreview, TagView } from '../types';
import { AddAccountModal } from './accounts/AddAccountModal';
import { CooldownBadge } from './accounts/CooldownBadge';
import { PoolStatusBadge } from './accounts/PoolStatusBadge';
import { usePoolStatus } from '../hooks/usePoolStatus';
import { CreditCell } from './accounts/CreditCell';
import { CreditsExpireBadge } from './accounts/CreditsExpireBadge';
import { DeleteAccountConfirmModal } from './accounts/DeleteConfirmModals';
import { EditAccountModal } from './accounts/EditAccountModal';
import { GroupSelect } from './accounts/GroupSelect';
import { GroupsModal, computePoolBadges } from './accounts/GroupsModal';
import { TagChips } from './accounts/TagSelect';
import { AccountTagsEditModal, TagsModal } from './accounts/TagsModal';
import { HelpModal } from './accounts/HelpModal';
import { ImportPreviewModal } from './accounts/ImportPreviewModal';
import { JwtStatusBadge } from './accounts/JwtStatusBadge';
import { JwtViewModal } from './accounts/JwtViewModal';
import { OAuthLoginModal } from './accounts/OAuthLoginModal';
import { PayIdentityBadge } from './accounts/PayIdentityBadge';
import { RefreshTokenBadge } from './accounts/RefreshTokenBadge';

export default function Accounts() {
  const accounts = useAppStore((s) => s.accounts);
  const groups = useAppStore((s) => s.groups);
  const refreshAccounts = useAppStore((s) => s.refreshAccounts);
  const refreshGroups = useAppStore((s) => s.refreshGroups);
  const addAccount = useAppStore((s) => s.addAccount);
  const deleteAccount = useAppStore((s) => s.deleteAccount);
  const updateAccount = useAppStore((s) => s.updateAccount);
  const createGroup = useAppStore((s) => s.createGroup);
  const updateGroup = useAppStore((s) => s.updateGroup);
  const removeGroup = useAppStore((s) => s.removeGroup);
  const moveAccount = useAppStore((s) => s.moveAccount);
  const refreshRemainingCredits = useAppStore((s) => s.refreshRemainingCredits);
  const cooldownClear = useAppStore((s) => s.cooldownClear);
  const refreshJwt = useAppStore((s) => s.refreshJwt);
  const toast = useAppStore((s) => s.pushToast);
  const oauthLogin = useAppStore((s) => s.oauthLogin);
  // 运行期限流/冷却徽标（issue #178）：429 软冷却/积分耗尽硬冷却只在网关内存池，联表注入
  const poolStatus = usePoolStatus('trae');

  const [filter, setFilter] = useState<string>('all');
  const [addOpen, setAddOpen] = useState(false);
  const [groupOpen, setGroupOpen] = useState(false);
  // 共享标签体系（P1 需求③）：定义列表 + 全量 uid→tag_ids 映射 + 编辑弹框目标
  const [tagDefs, setTagDefs] = useState<TagView[]>([]);
  const [tagMap, setTagMap] = useState<Record<string, string[]>>({});
  const [tagsOpen, setTagsOpen] = useState(false);
  const [tagEditTarget, setTagEditTarget] = useState<AccountView | null>(null);
  // 池来源徽标（需求①可选增强）：groupId → 在哪些池有成员
  const [poolBadges, setPoolBadges] = useState<Record<string, string[]>>({});
  const [editTarget, setEditTarget] = useState<AccountView | null>(null);
  const [jwtTarget, setJwtTarget] = useState<AccountView | null>(null);
  const [oauthOpen, setOAuthOpen] = useState(false);
  // 行内「重新登录」目标账号（无/失效 refresh_token 的账号定向 OAuth）
  const [reloginTarget, setReloginTarget] = useState<AccountView | null>(null);
  const [helpOpen, setHelpOpen] = useState(false);
  // 导入账号进行中（按钮 loading，防重复点击）
  const [importing, setImporting] = useState(false);
  // F-46 导入预览：文件内容 + 预览数据 + 勾选的账号下标
  const [importContent, setImportContent] = useState('');
  const [importPreviewData, setImportPreviewData] = useState<ImportPreview | null>(null);
  const [importSelected, setImportSelected] = useState<Set<number>>(new Set());
  // 删除确认（禁 window.confirm，红线）：删除账号
  const [deleteTarget, setDeleteTarget] = useState<AccountView | null>(null);
  // 导出凭证确认（审查 P0-2；禁 window.confirm，红线）：Trae 导出恒含明文 JWT / refreshToken
  const [exportConfirming, setExportConfirming] = useState(false);
  // 导出进行中（审查 #18 防双击）：Modal 不响应关闭，确认按钮禁用 + 旋转图标
  const [exportBusy, setExportBusy] = useState(false);
  // Web 版文件选择：隐藏 input 触发系统文件选择框
  const importInputRef = useRef<HTMLInputElement>(null);
  // 刷新防重入（审查 F3.1）：连点会对上游逐账号重复发积分查询（易频控）
  const [refreshBusy, setRefreshBusy] = useState(false);
  // 删除确认防连点（审查 F3.4）：1s withMinDelay 窗口内可二次触发（Buddy 版已修，Trae 版对齐）
  const [deleteBusy, setDeleteBusy] = useState(false);
  // 行内操作互斥（审查 F3.5，对齐 Buddy 版 rowOp）：解除冷却/刷新 JWT 期间禁重复触发
  const [rowOpUid, setRowOpUid] = useState<string | null>(null);
  // 分选操作：null 表示全部账号，非空表示仅导出勾选账号
  const [exportIds, setExportIds] = useState<string[] | null>(null);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [batchDeleteOpen, setBatchDeleteOpen] = useState(false);
  const [batchBusy, setBatchBusy] = useState(false);

  const filtered = useMemo(() => {
    if (filter === 'all') return accounts;
    if (filter === 'ungrouped') return accounts.filter((a) => !a.group_id);
    return accounts.filter((a) => a.group_id === filter);
  }, [accounts, filter]);

  const selectedAccounts = useMemo(
    () => accounts.filter((a) => selectedIds.has(a.user_id)),
    [accounts, selectedIds],
  );
  const allVisibleSelected =
    filtered.length > 0 && filtered.every((a) => selectedIds.has(a.user_id));

  const changeFilter = (next: string) => {
    setFilter(next);
    setSelectedIds(new Set());
  };

  const toggleSelection = (uid: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(uid)) next.delete(uid);
      else next.add(uid);
      return next;
    });
  };

  const selectAllVisible = () => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      filtered.forEach((a) => next.add(a.user_id));
      return next;
    });
  };

  const clearSelection = () => setSelectedIds(new Set());

  // 共享标签加载/维护（P1 需求③）
  const refreshTags = async () => {
    try {
      const [defs, map] = await Promise.all([api.tags.list(), api.tags.map()]);
      setTagDefs(defs);
      setTagMap(map);
    } catch (err) {
      toast('error', `标签加载失败：${String(err)}`);
    }
  };
  const saveAccountTags = async (uid: string, ids: string[]) => {
    try {
      await api.tags.setAccountTags(uid, ids);
      await refreshTags();
      await refreshAccounts();
      toast('success', '标签已更新');
    } catch (err) {
      toast('error', `标签保存失败：${String(err)}`);
      throw err;
    }
  };

  useEffect(() => {
    void refreshAccounts();
    void refreshGroups();
    void refreshTags();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshAccounts, refreshGroups]);

  // 设备绑定分布预警（issue #270）：真实凭证绑定数达阈值或已被服务端标记超限时横幅提示。
  // 随账号列表变化重拉（OAuth 登录/删除账号后回到本页即可见最新分布）；
  // 记录请求序号丢弃过期响应（审查修复：快速连续变化时后完成者覆盖旧序，防短暂显示陈旧分布）
  const [deviceBindings, setDeviceBindings] = useState<DeviceBindingStat[]>([]);
  const deviceBindingsSeq = useRef(0);
  const deviceBindingsFailedRef = useRef(false);
  useEffect(() => {
    const seq = ++deviceBindingsSeq.current;
    api.accounts
      .deviceBindingStats()
      .then((rows) => {
        if (seq === deviceBindingsSeq.current) {
          deviceBindingsFailedRef.current = false;
          setDeviceBindings(rows);
        }
      })
      .catch((err) => {
        // 2026-12-16 审查：预警横幅是安全提示面，静默失败会让「绑定超限致全部
        // 账号不可用」场景失去预警（假阴性）。补 toast 反馈，不影响账号主流程；
        // 仅首失败提示一次，恢复成功后复位——后端持续不可用时避免每个刷新周期刷屏
        if (seq === deviceBindingsSeq.current) {
          if (!deviceBindingsFailedRef.current) {
            deviceBindingsFailedRef.current = true;
            toast('error', `设备绑定统计加载失败：${String(err)}`);
          }
        }
      });
  }, [accounts]);

  /** 服务端绑定上限未知（用户反馈 15 个账号触发），10 起预警 */
  const DEVICE_BINDING_WARN_THRESHOLD = 10;
  const riskyBindings = useMemo(
    () =>
      deviceBindings.filter(
        (d) => d.saturated || (d.source === 'real' && d.bound_accounts >= DEVICE_BINDING_WARN_THRESHOLD),
      ),
    [deviceBindings],
  );

  const onDelete = async (a: AccountView) => {
    setDeleteTarget(a);
  };

  const confirmDelete = async () => {
    if (!deleteTarget || deleteBusy) return;
    setDeleteBusy(true);
    try {
      await withMinDelay(deleteAccount(deleteTarget.user_id, true));
    } finally {
      setDeleteBusy(false);
      setDeleteTarget(null);
    }
  };

  /** 行内操作互斥执行（审查 F3.5）：同账号操作进行中再次点击直接忽略 */
  const confirmBatchDelete = async () => {
    if (batchBusy || selectedAccounts.length === 0) return;
    setBatchBusy(true);
    try {
      const outcome = await runBatch(selectedAccounts, (a) => a.user_id, async (a) => {
        await api.accounts.delete(a.user_id, true);
      });
      setSelectedIds((prev) => {
        const next = new Set(prev);
        outcome.succeeded.forEach((uid) => next.delete(uid));
        return next;
      });
      void refreshAccounts();
      setBatchDeleteOpen(false);
      if (outcome.failed.length === 0) {
        toast('success', `已删除 ${outcome.succeeded.length} 个账号`);
      } else {
        toast(
          'warn',
          `已删除 ${outcome.succeeded.length} 个账号，${outcome.failed.length} 个失败；失败项仍保持选中可重试`,
        );
      }
    } finally {
      setBatchBusy(false);
    }
  };

  const runRowOp = async (uid: string, op: () => Promise<void>) => {
    if (rowOpUid) return;
    setRowOpUid(uid);
    try {
      await op();
    } finally {
      setRowOpUid(null);
    }
  };

  /** 刷新防重入（审查 F3.1） */
  const onRefresh = async () => {
    if (refreshBusy) return;
    setRefreshBusy(true);
    try {
      await Promise.all([refreshAccounts(), refreshRemainingCredits()]);
    } finally {
      setRefreshBusy(false);
    }
  };

  const copyJwt = async (jwt: string) => {
    if (await copyText(jwt)) {
      toast('success', 'JWT 已复制到剪贴板');
    } else {
      toast('error', '复制失败，请手动选择文本复制');
    }
  };

  const exportAccounts = () => {
    if (accounts.length === 0) {
      toast('warn', '没有账号可导出');
      return;
    }
    // 凭证导出强确认（审查 P0-2；禁 window.confirm，红线）：导出文件恒含明文 JWT / refreshToken
    setExportIds(null);
    setExportConfirming(true);
  };

  const exportSelectedAccounts = () => {
    if (selectedAccounts.length === 0) {
      toast('warn', '请先勾选要导出的账号');
      return;
    }
    setExportIds(selectedAccounts.map((a) => a.user_id));
    setExportConfirming(true);
  };

  const doExportAccounts = async () => {
    if (exportBusy) return; // 审查 #18：防双击重复导出
    setExportConfirming(false);
    const ids = exportIds;
    setExportBusy(true);
    try {
      const payload = await api.accounts.exportRaw(ids ?? undefined);
      // 条数以导出载荷实际条数为准（stale selection：勾选后账号被他端删除时，
      // 后端按 ids 只导出命中项，请求条数会高估——对齐 Buddy 页口径）
      const count = Array.isArray((payload as { accounts?: unknown[] }).accounts)
        ? (payload as { accounts: unknown[] }).accounts.length
        : ids?.length ?? accounts.length;
      const content = JSON.stringify(payload, null, 2);
      const fileStamp = new Date().toISOString().slice(0, 19).replace(/[T:]/g, '-');
      // Web 版导出：Blob 下载（替代桌面 save 对话框）
      const blob = new Blob([content], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `trae-accounts${ids ? '-selected' : ''}-${fileStamp}.json`;
      a.click();
      // 延迟回收 blob URL：click() 后立即 revoke 可能中断部分浏览器对 blob 的异步读取
      setTimeout(() => URL.revokeObjectURL(url), 1_000);
      toast('success', `已导出 ${count} 个账号`);
      if (ids) clearSelection();
    } catch (err) {
      toast('error', `导出失败：${String(err)}`);
    } finally {
      setExportBusy(false);
      setExportConfirming(false);
    }
  };

  // Web 版导入：选择文件读文本后走既有预览 + 导入流程
  const handleImportFile = async (file: File) => {
    if (importing) return;
    setImporting(true);
    try {
      const content = await file.text();
      // F-46：先预览解析，再由用户勾选确认后按索引导入
      const preview = await api.accounts.importPreview(content);
      if (preview.total === 0) {
        toast('warn', '导入文件中没有账号，请核对文件内容');
        return;
      }
      setImportContent(content);
      setImportPreviewData(preview);
      // 默认勾选：账号池中不存在且带 JWT 的账号；已存在的默认不勾
      setImportSelected(
        new Set(preview.accounts.filter((a) => !a.exists && a.has_jwt).map((a) => a.index)),
      );
    } catch (err) {
      toast('error', `读取导入文件失败：${String(err)}`);
    } finally {
      setImporting(false);
    }
  };

  const toggleImportItem = (index: number) => {
    setImportSelected((prev) => {
      const next = new Set(prev);
      if (next.has(index)) {
        next.delete(index);
      } else {
        next.add(index);
      }
      return next;
    });
  };

  const confirmImport = async () => {
    if (!importPreviewData || importing) return;
    const only = [...importSelected];
    if (only.length === 0) {
      toast('warn', '请至少勾选一个要导入的账号');
      return;
    }
    setImporting(true);
    try {
      const report = await api.accounts.importAccounts(importContent, only);
      toast(
        'success',
        `导入完成：新增 ${report.added} 个账号，跳过 ${report.skipped} 个重复${report.groups_added ? `，新增分组 ${report.groups_added} 个` : ''}${
          report.tags_restored || report.tags_ignored
            ? `，标签绑定恢复 ${report.tags_restored ?? 0} 条${report.tags_ignored ? `（未知标签忽略 ${report.tags_ignored}）` : ''}`
            : ''
        }`,
      );
      setImportPreviewData(null);
      setImportContent('');
      void refreshAccounts();
      void refreshGroups();
    } catch (err) {
      toast('error', `导入失败：${String(err)}`);
    } finally {
      setImporting(false);
    }
  };

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="Trae · 账号管理"
        desc="多账号入池 · JWT 续期"
        leftExtra={
          <button
            onClick={() => setHelpOpen(true)}
            title="使用帮助"
            className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-sky-100 text-sky-600 shadow-sm transition hover:bg-sky-200 hover:shadow dark:bg-sky-500/15 dark:text-sky-300 dark:hover:bg-sky-500/25"
          >
            <HelpCircle size={17} />
          </button>
        }
        actions={
          <>
            <button onClick={() => void onRefresh()} disabled={refreshBusy} className="btn-outline" title="刷新账号列表与积分数据">
              {refreshBusy ? <Loader2 size={15} className="animate-spin" /> : <RefreshCw size={15} />} 刷新
            </button>
            <button onClick={() => setOAuthOpen(true)} className="btn-outline" title="通过 OAuth 授权登录添加账号">
              <Globe size={15} /> OAuth 登录
            </button>
            <button onClick={() => setAddOpen(true)} className="btn-outline" title="手动粘贴 JWT 添加账号">
              <Plus size={15} /> 添加账号
            </button>
            <button onClick={() => exportAccounts()} className="btn-outline" title="导出所有账号为 JSON 文件">
              <Download size={15} /> 导出账号
            </button>
            <button
              onClick={() => importInputRef.current?.click()}
              disabled={importing}
              className={importing ? 'btn-outline cursor-not-allowed opacity-60' : 'btn-outline'}
              title="从导出的 JSON 文件导入账号（自动去重）"
            >
              {importing ? <Loader2 size={15} className="animate-spin" /> : <Upload size={15} />} 导入账号
            </button>
            <button
              onClick={() => {
                setGroupOpen(true);
                // 池来源徽标：共享分组三池成员并集按前缀统计（可选增强，失败静默）
                api.groups
                  .sharedList()
                  .then((defs) => setPoolBadges(computePoolBadges(defs)))
                  .catch(() => {});
              }}
              className="btn-outline"
              title="管理账号分组"
            >
              <Tags size={15} /> 分组管理
            </button>
            <button onClick={() => void refreshTags().then(() => setTagsOpen(true))} className="btn-outline" title="管理共享标签（三池通用）">
              <Tag size={15} /> 标签管理
            </button>
          </>
        }
      />

      {/* 隐藏文件选择框：导入账号（Web 版，替代桌面 open 对话框） */}
      <input
        ref={importInputRef}
        type="file"
        accept=".json,application/json"
        className="hidden"
        onChange={(e) => {
          const f = e.target.files?.[0];
          e.target.value = '';
          if (f) void handleImportFile(f);
        }}
      />

      {riskyBindings.length > 0 && (
        <div className="mb-5 flex items-start gap-3 rounded-lg border border-amber-300 bg-amber-50 p-4 text-sm dark:border-amber-700 dark:bg-amber-900/20">
          <AlertTriangle size={18} className="mt-0.5 shrink-0 text-amber-500" />
          <div className="text-amber-700 dark:text-amber-300">
            <div className="font-medium">
              检测到 {riskyBindings.length} 台设备的账号绑定数接近或达到服务端上限
            </div>
            <div className="mt-0.5 text-xs">
              服务端按设备统计账号绑定数，超限后该设备上的全部账号将无法使用（报错「该设备绑定的账户数量已达上限」），且删除本地账号不会解除绑定：
              {riskyBindings.map((d) => (
                <div key={d.device_id}>
                  {/* 短串（<10 位）首尾切片会重叠，直接展示全串（审查修复） */}
                  · 设备 {d.device_id.length >= 10 ? `${d.device_id.slice(0, 6)}…${d.device_id.slice(-4)}` : d.device_id}
                  （{d.source === 'real' ? '本机凭证' : d.source === 'synthetic' ? '虚拟设备' : '派生设备'}）绑定 {d.bound_accounts} 个账号
                  {d.saturated ? (d.saturated_since ? `，已被服务端标记超限（${d.saturated_since}）` : '，已被服务端标记超限') : ''}
                  ：{d.account_names.join('、')}
                </div>
              ))}
              解决：对相关账号重新执行一次 OAuth 登录（自动轮换到未绑定设备或独立虚拟设备身份），并在 Trae 客户端解绑不再使用的账号以释放配额。
            </div>
          </div>
        </div>
      )}

      <div className="mb-3 flex flex-wrap items-center gap-2 text-sm">
        <button
          onClick={() => changeFilter('all')}
          className={`chip border ${filter === 'all' ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
        >
          全部 ({accounts.length})
        </button>
        <button
          onClick={() => changeFilter('ungrouped')}
          className={`chip border ${filter === 'ungrouped' ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
        >
          未分组 ({accounts.filter((a) => !a.group_id).length})
        </button>
        {groups.map((g) => (
          <button
            key={g.id}
            onClick={() => changeFilter(g.id)}
            className={`chip border ${filter === g.id ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
            style={{ borderColor: filter === g.id ? g.color : undefined }}
          >
            <span className="inline-block h-2 w-2 rounded-full" style={{ background: g.color }} />
            {g.name} ({g.count})
          </button>
        ))}
      </div>

      <AccountSelectionBar
        selectedCount={selectedAccounts.length}
        visibleCount={filtered.length}
        busy={batchBusy}
        onSelectAll={selectAllVisible}
        onClear={clearSelection}
        onExport={() => exportSelectedAccounts()}
        onDelete={() => setBatchDeleteOpen(true)}
      />

      <div className="card overflow-hidden" role="region" aria-label="Trae 账号列表" tabIndex={0}>
        {filtered.length === 0 ? (
          <div className="p-6">
            <EmptyState
              icon={<Plus size={28} />}
              title={filter === 'all' ? '还没有账号' : '此分组下没有账号'}
              hint="点击右上角「添加账号」粘贴 JWT，或使用 OAuth 登录授权添加。"
            />
          </div>
        ) : (
          <table className="w-full text-sm">
            <thead className="bg-slate-50 text-xs uppercase text-slate-500 dark:bg-zinc-900">
              <tr>
                <th scope="col" className="px-4 py-2 text-left">
                  <input
                    type="checkbox"
                    aria-label="选择当前列表中的全部账号"
                    checked={allVisibleSelected}
                    onChange={() => (allVisibleSelected ? clearSelection() : selectAllVisible())}
                    className="h-4 w-4 cursor-pointer"
                  />
                </th>
                <th scope="col" className="px-4 py-2 text-left">账号</th>
                <th scope="col" className="px-4 py-2 text-left">分组</th>
                <th scope="col" className="px-4 py-2 text-left">标签</th>
                <th scope="col" className="px-4 py-2 text-left">JWT</th>
                <th scope="col" className="px-4 py-2 text-left">设备 ID</th>
                <th scope="col" className="px-4 py-2 text-left">今日</th>
                <th scope="col" className="px-4 py-2 text-left">冷却</th>
                <th scope="col" className="px-4 py-2 text-right">可用积分</th>
                <th scope="col" className="px-4 py-2 text-left">积分过期</th>
                <th scope="col" className="px-4 py-2 text-right">今日新增积分</th>
                <th scope="col" className="px-4 py-2 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              {filtered.map((a) => {
                return (
                  <tr key={a.user_id} className="row-hover border-t border-slate-200 dark:border-zinc-800">
                    <td className="px-4 py-3">
                      <input
                        type="checkbox"
                        aria-label={`选择账号 ${a.name}`}
                        checked={selectedIds.has(a.user_id)}
                        onChange={() => toggleSelection(a.user_id)}
                        className="h-4 w-4 cursor-pointer"
                      />
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex items-center gap-1.5">
                        <span className="font-medium">{a.name}</span>
                        <PayIdentityBadge
                          identity={a.pay_identity}
                          expire={a.membership_expire}
                          nextBilling={a.membership_next_billing}
                        />
                      </div>
                      <div className="text-xs text-slate-400">{a.user_id}</div>
                    </td>
                    <td className="px-4 py-3">
                      <GroupSelect
                        value={a.group_id}
                        groups={groups}
                        onChange={(gid) => void moveAccount(a.user_id, gid)}
                      />
                    </td>
                    <td className="px-4 py-3">
                      <TagChips
                        tagIds={tagMap[a.user_id] ?? a.tags}
                        allTags={tagDefs}
                        onEdit={() => setTagEditTarget(a)}
                      />
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex items-center gap-1">
                        <JwtStatusBadge hours={a.jwt_exp_hours} />
                        {a.has_refresh_token && (
                          <span title="支持自动刷新" className="text-sky-500">
                            <Zap size={12} />
                          </span>
                        )}
                        {/* F-78 批次 3：refresh_token 生命周期（失效/连续失败/即将过期）+ 凭证保存时间；missing=历史导入无凭证（issue #76 痛点②） */}
                        <RefreshTokenBadge
                          invalid={a.refresh_token_invalid}
                          fails={a.refresh_token_fails}
                          expiresAt={a.refresh_token_expires_at}
                          savedAt={a.auth_saved_at}
                          missing={!a.has_refresh_token}
                        />
                        <button
                          title="查看 JWT"
                          onClick={() => setJwtTarget(a)}
                          className="btn-ghost !p-1"
                        >
                          <Eye size={13} />
                        </button>
                      </div>
                    </td>
                    <td className="px-4 py-3 font-mono text-xs text-slate-500">{a.device_id_masked ?? '-'}</td>
                    <td className="px-4 py-3">
                      {a.checked_today ? (
                        <Badge tone="green">已签</Badge>
                      ) : (
                        <Badge tone="slate">未签</Badge>
                      )}
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex flex-wrap items-center gap-1">
                        {a.cooldown_type ? (
                          <CooldownBadge type={a.cooldown_type} until={a.cooldown_until} />
                        ) : (
                          <span className="text-xs text-slate-300">-</span>
                        )}
                        {/* 运行期限流/冷却（issue #178）：与持久表签到冷却并存，无则不渲染 */}
                        <PoolStatusBadge status={poolStatus.get(a.user_id)} />
                      </div>
                    </td>
                    <td className="px-4 py-3 text-right">
                      <CreditCell account={a} />
                    </td>
                    <td className="px-4 py-3">
                      <CreditsExpireBadge expireAt={a.credits_expire_at} />
                    </td>
                    <td className="px-4 py-3 text-right tabular-nums">
                      {a.credits != null ? a.credits.toLocaleString() : '-'}
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex justify-end gap-1">
                        <button title="编辑账号" onClick={() => setEditTarget(a)} className="btn-ghost !p-2">
                          <Pencil size={14} />
                        </button>
                        {a.cooldown_type && (
                          <button
                            title="解除冷却"
                            onClick={() => void runRowOp(a.user_id, () => cooldownClear(a.user_id))}
                            disabled={rowOpUid !== null}
                            className="btn-ghost !p-2 text-sky-500 hover:bg-sky-50 disabled:cursor-not-allowed disabled:opacity-50 dark:hover:bg-sky-500/10"
                          >
                            <Snowflake size={14} />
                          </button>
                        )}
                        {a.has_refresh_token && (
                          <button
                            title="刷新 JWT"
                            onClick={() => void runRowOp(a.user_id, () => refreshJwt(a.user_id))}
                            disabled={rowOpUid !== null}
                            className="btn-ghost !p-2 text-sky-500 hover:bg-sky-50 disabled:cursor-not-allowed disabled:opacity-50 dark:hover:bg-sky-500/10"
                          >
                            <Zap size={14} />
                          </button>
                        )}
                        {/* 重新 OAuth 登录：无 refresh_token / RT 失效 / RT 已过期
                            的账号无法自动续期，定向重新授权更新凭证（后端按 uid 校验防登错）。
                            地球图标语义=打开浏览器授权；sky 配色在全部主题上均有足够对比 */}
                        {(!a.has_refresh_token ||
                          a.refresh_token_invalid ||
                          (a.refresh_token_expires_at != null &&
                            a.refresh_token_expires_at > 0 &&
                            a.refresh_token_expires_at <= Math.floor(Date.now() / 1000))) && (
                          <button
                            title="重新 OAuth 登录（浏览器授权，为该账号重新获取 JWT / refresh_token）"
                            onClick={() => setReloginTarget(a)}
                            disabled={rowOpUid !== null}
                            className="btn-ghost !p-2 text-sky-600 hover:bg-sky-50 disabled:cursor-not-allowed disabled:opacity-40 dark:text-sky-400 dark:hover:bg-sky-500/10"
                          >
                            <Globe size={14} />
                          </button>
                        )}
                        <button title="删除" onClick={() => void onDelete(a)} className="btn-ghost !p-2 text-rose-500 hover:bg-rose-50 dark:hover:bg-rose-500/10">
                          <Trash2 size={14} />
                        </button>
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
      </div>

      <AddAccountModal
        open={addOpen}
        onClose={() => setAddOpen(false)}
        groups={groups}
        onSubmit={async (name, jwt, gid) => {
          try {
            await addAccount(name, jwt, gid);
            setAddOpen(false);
          } catch {
            /* toast 已发出 */
          }
        }}
      />
      <EditAccountModal
        account={editTarget}
        onClose={() => setEditTarget(null)}
        onSubmit={async (name, jwt) => {
          if (!editTarget) return;
          try {
            await updateAccount(editTarget.user_id, name, jwt);
            setEditTarget(null);
          } catch {
            /* toast 已发出 */
          }
        }}
      />
      <JwtViewModal
        account={jwtTarget}
        onClose={() => setJwtTarget(null)}
        onCopy={copyJwt}
      />
      <GroupsModal
        open={groupOpen}
        onClose={() => setGroupOpen(false)}
        groups={groups}
        poolBadges={poolBadges}
        onCreate={async (name, color) => {
          await createGroup(name, color);
        }}
        onRename={async (id, name) => {
          await updateGroup(id, { name });
        }}
        onRecolor={async (id, color) => {
          await updateGroup(id, { color });
        }}
        onDelete={async (id) => {
          await removeGroup(id);
        }}
      />
      <TagsModal
        open={tagsOpen}
        onClose={() => setTagsOpen(false)}
        tags={tagDefs}
        onCreate={async (name, color) => {
          try {
            await api.tags.create(name, color);
            await refreshTags();
          } catch (err) {
            // 审查 F5：异常兜底 toast（对齐 Buddy/Qoder 账号页），重抛由弹框保留输入便于重试
            toast('error', `创建标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.tags.update(id, { name });
            await refreshTags();
            toast('success', `标签已重命名为「${name}」`);
          } catch (err) {
            toast('error', `重命名标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.tags.update(id, { color });
            await refreshTags();
            toast('success', '标签颜色已更新');
          } catch (err) {
            toast('error', `修改标签颜色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.tags.remove(id);
            await refreshTags();
            toast('success', '标签已删除，引用已清理');
          } catch (err) {
            toast('error', `删除标签失败：${String(err)}`);
            throw err;
          }
        }}
      />
      <AccountTagsEditModal
        open={tagEditTarget != null}
        onClose={() => setTagEditTarget(null)}
        accountName={tagEditTarget?.name ?? ''}
        tags={tagDefs}
        selected={tagEditTarget ? (tagMap[tagEditTarget.user_id] ?? tagEditTarget.tags ?? []) : []}
        onSave={async (ids) => {
          if (!tagEditTarget) return;
          await saveAccountTags(tagEditTarget.user_id, ids);
        }}
      />
      <DeleteAccountConfirmModal
        target={deleteTarget}
        busy={deleteBusy}
        onClose={() => setDeleteTarget(null)}
        onConfirm={() => void confirmDelete()}
      />
      <BatchDeleteConfirmModal
        open={batchDeleteOpen}
        names={selectedAccounts.map((a) => a.name || a.user_id)}
        busy={batchBusy}
        warnDeviceBinding
        onClose={() => setBatchDeleteOpen(false)}
        onConfirm={() => void confirmBatchDelete()}
      />
      {/* 导出凭证确认弹框（审查 P0-2；禁 window.confirm，红线） */}
      <Modal
        open={exportConfirming}
        onClose={() => {
          if (!exportBusy) setExportConfirming(false); // 审查 #18：导出中禁止关闭
        }}
        title="确认导出明文凭证"
        footer={
          <>
            <button className="btn-outline" disabled={exportBusy} onClick={() => setExportConfirming(false)}>
              取消
            </button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              disabled={exportBusy}
              onClick={() => void doExportAccounts()}
            >
              {exportBusy ? <Loader2 size={14} className="animate-spin" /> : null} 我已知晓风险，继续导出
            </button>
          </>
        }
      >
        <div className="space-y-3 text-sm">
          <div>即将导出 {exportIds?.length ?? accounts.length} 个账号，文件包含明文 JWT / refreshToken 凭证（等同密码）。</div>
          <div className="flex items-start gap-2 rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-300">
            <ShieldAlert size={14} className="mt-0.5 shrink-0" />
            <span>仅应在可信环境用于账号迁移，导出后请妥善保管，切勿通过不可信渠道传输。</span>
          </div>
        </div>
      </Modal>
      <OAuthLoginModal
        open={oauthOpen || reloginTarget !== null}
        relogin={
          reloginTarget
            ? { userId: reloginTarget.user_id, accountName: reloginTarget.name }
            : null
        }
        onClose={() => {
          setOAuthOpen(false);
          setReloginTarget(null);
        }}
        groups={groups}
        onLogin={async (callbackUrl, accountName, groupId, expectUid) => {
          try {
            await oauthLogin(callbackUrl, accountName, groupId, expectUid);
            setOAuthOpen(false);
            setReloginTarget(null);
          } catch {
            /* toast 已发出 */
          }
        }}
      />
      <HelpModal open={helpOpen} onClose={() => setHelpOpen(false)} />
      <ImportPreviewModal
        preview={importPreviewData}
        selected={importSelected}
        importing={importing}
        onClose={() => setImportPreviewData(null)}
        onToggle={toggleImportItem}
        onSelectOnly={setImportSelected}
        onConfirm={() => void confirmImport()}
      />
    </div>
  );
}
