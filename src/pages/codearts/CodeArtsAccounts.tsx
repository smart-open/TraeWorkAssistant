import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  CalendarCheck,
  ClipboardPaste,
  Download,
  HelpCircle,
  KeyRound,
  Loader2,
  LogIn,
  Pencil,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
  Tag,
  Tags,
  Trash2,
  Upload,
  UserPlus,
  Users,
} from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import AccountSelectionBar from '../../components/AccountSelectionBar';
import BatchDeleteConfirmModal from '../../components/BatchDeleteConfirmModal';
import { Badge, EmptyState, Modal } from '../../components/ui';
// 审查 #16：listen 走 web 桥（lib/tauri），浏览器环境无 @tauri-apps/api 运行时
import { api, listen } from '../../lib/tauri';
import { runBatch } from '../../lib/batch';
import { cn } from '../../lib/cn';
import { GroupSelect } from '../accounts/GroupSelect';
import { GroupsModal, computePoolBadges } from '../accounts/GroupsModal';
import { AccountTagsEditModal, TagsModal } from '../accounts/TagsModal';
import { TagChips } from '../accounts/TagSelect';
import { useAppStore } from '../../store';
import type { CodeartsAccountView, CodeartsCheckinRecord, CodeartsImportPreview, GroupView, TagView } from '../../types';

/**
 * codearts-accounts 账号管理：账号列表 + AK/SK 手工录入 + 华为云 OAuth 登录
 * （PKCE+DPoP，系统浏览器授权不抢占窗口）+ 改名/备注/分组 + 今日签到状态列
 * + 标签管理（各池共享）+ 帮助 / 导出账号（含明文凭据，强确认）/ 导入账号（预览勾选）
 * / 分组管理。
 */
type ConfirmTarget = { kind: 'remove'; account: CodeartsAccountView } | null;

/** 今日签到结果按账号去重：同账号多条取优先级最高状态（success > already > fail）。 */
const dedupTodayStatus = (records: CodeartsCheckinRecord[]): Map<string, CodeartsCheckinRecord> => {
  const todayKey = new Date().toLocaleDateString('sv-SE');
  const rank = (st: string) => (st === 'success' ? 3 : st === 'already' ? 2 : st === 'fail' ? 1 : 0);
  const best = new Map<string, CodeartsCheckinRecord>();
  for (const r of records) {
    if (r.date !== todayKey || !r.user_id) continue;
    const prev = best.get(r.user_id);
    if (!prev || rank(r.status) > rank(prev.status)) best.set(r.user_id, r);
  }
  return best;
};

/** OAuth 凭据是否临近到期（<1h 提示，续期在到期前 30min 自动触发） */
const credExpiring = (ts: number) => ts - Date.now() / 1000 < 3600;

/** 凭据到期时间格式化（相对描述优先，精确时间兜底） */
const fmtCredExpiry = (ts: number): string => {
  const left = ts - Date.now() / 1000;
  if (left <= 0) return '凭据已到期（待续期）';
  if (left < 3600) return `凭据 ${Math.max(1, Math.round(left / 60))} 分钟后到期`;
  if (left < 86400) return `凭据 ${Math.round(left / 3600)} 小时后到期`;
  return `凭据有效期至 ${new Date(ts * 1000).toLocaleString('sv-SE', { hour12: false })}`;
};

export default function CodeArtsAccounts() {
  const pushToast = useAppStore((s) => s.pushToast);
  const [accounts, setAccounts] = useState<CodeartsAccountView[]>([]);
  const [groups, setGroups] = useState<GroupView[]>([]);
  const [loading, setLoading] = useState(true);
  // AK/SK 录入弹框（SK 等同密码，关闭即清空残留）
  const [showImport, setShowImport] = useState(false);
  const [impName, setImpName] = useState('');
  const [impAk, setImpAk] = useState('');
  const [impSk, setImpSk] = useState('');
  const [impGroup, setImpGroup] = useState<string | null>(null);
  const [importing, setImporting] = useState(false);
  // 华为云 OAuth 登录（进度弹框 + 授权页链接展示；docker 无回环回调服务器，
  // 手动粘贴回调 URL/授权码为唯一完成通道）
  const [oauthRunning, setOauthRunning] = useState(false);
  const [oauthMsg, setOauthMsg] = useState('');
  const [oauthUrl, setOauthUrl] = useState('');
  // 粘贴主路径：浏览器完成华为云授权后，把回调链接（或裸授权码）粘贴回来换取凭据
  const [pasteOpen, setPasteOpen] = useState(false);
  const [pasteCode, setPasteCode] = useState('');
  const [pasteBusy, setPasteBusy] = useState(false);
  // 编辑弹框（改名/备注/分组）
  const [editing, setEditing] = useState<CodeartsAccountView | null>(null);
  const [editName, setEditName] = useState('');
  const [editNote, setEditNote] = useState('');
  const [editGroup, setEditGroup] = useState<string | null>(null);
  const [editBusy, setEditBusy] = useState(false);
  // 破坏性操作确认（禁 window.confirm）
  const [confirmTarget, setConfirmTarget] = useState<ConfirmTarget>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);
  // 帮助 / 分组管理
  const [helpOpen, setHelpOpen] = useState(false);
  const [groupOpen, setGroupOpen] = useState(false);
  const [poolBadges, setPoolBadges] = useState<Record<string, string[]>>({});
  // 分组筛选：'all' | 'ungrouped' | group_id
  const [filter, setFilter] = useState('all');
  // 导出（含明文 AK/SK，必须先强确认）/ 导入（预览 + 勾选）
  const [exportConfirming, setExportConfirming] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [importContent, setImportContent] = useState('');
  const [importPreviewData, setImportPreviewData] = useState<CodeartsImportPreview | null>(null);
  const [importSelected, setImportSelected] = useState<Set<number>>(new Set());
  const [fileImporting, setFileImporting] = useState(false);
  // Web 版导入文件选择（隐藏 input；桌面版 dialog 插件为 OS 专属，docker 不含）
  const importFileRef = useRef<HTMLInputElement>(null);
  // 手动粘贴提交在途标记：submit_code 的终态会同时经 done 事件与提交函数返回两条
  // 通道到达，事件侧 toast 让位给提交侧（1.7.0 审查修复）
  const pasteDoneRef = useRef(false);
  // 标签管理（各池共享标签体系，与 Trae/Buddy/Qoder 账号页同款）
  const [tags, setTags] = useState<TagView[]>([]);
  const [tagMap, setTagMap] = useState<Record<string, string[]>>({});
  const [tagsOpen, setTagsOpen] = useState(false);
  const [tagEditing, setTagEditing] = useState<CodeartsAccountView | null>(null);
  // 今日签到状态映射（user_id → 优先级最高记录），表格列渲染用
  const [todayStatus, setTodayStatus] = useState<Map<string, CodeartsCheckinRecord>>(new Map());
  // 分选操作：null 表示全部账号，非空表示仅导出勾选账号
  const [exportIds, setExportIds] = useState<string[] | null>(null);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [batchDeleteOpen, setBatchDeleteOpen] = useState(false);
  const [batchBusy, setBatchBusy] = useState(false);
  // 手动凭证续期运行态（issue #236）
  const [renewing, setRenewing] = useState(false);

  // 按分组筛选后的账号（'all' / 'ungrouped' / 具体 group_id）
  const filtered = accounts.filter((a) =>
    filter === 'all' ? true : filter === 'ungrouped' ? !a.group_id : a.group_id === filter,
  );
  const selectedAccounts = useMemo(
    () => accounts.filter((a) => selectedIds.has(a.id)),
    [accounts, selectedIds],
  );
  const allVisibleSelected =
    filtered.length > 0 && filtered.every((a) => selectedIds.has(a.id));

  // 切筛选/分组时清空选中，避免对不可见账号执行批量操作
  const changeFilter = (next: string) => {
    setFilter(next);
    setSelectedIds(new Set());
  };

  const toggleSelection = (id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const selectAllVisible = () => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      filtered.forEach((a) => next.add(a.id));
      return next;
    });
  };

  const clearSelection = () => setSelectedIds(new Set());

  // 手动触发一轮全池凭证续期（issue #236）：调度 6h 空窗期内临期账号可手动补续
  const renewCredentials = async () => {
    setRenewing(true);
    try {
      const out = await api.codearts.credentialsRefresh();
      if (out.skipped) {
        pushToast('info', `续期未执行：${out.skipped}`);
      } else {
        pushToast(
          'success',
          `凭据续期完成：${out.refreshed ?? 0} 个账号已续期${out.needs_relogin ? `，${out.needs_relogin} 个需重新登录` : ''}`,
        );
        void refresh();
      }
    } catch (err) {
      pushToast('error', `凭据续期失败：${String(err)}`);
    } finally {
      setRenewing(false);
    }
  };

  const refreshTags = useCallback(async () => {
    try {
      const [list, map] = await Promise.all([api.tags.list(), api.tags.map()]);
      setTags(list);
      setTagMap(map);
    } catch {
      // 标签读取失败不阻塞账号列表展示
    }
  }, []);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const [accs, gs, today] = await Promise.all([
        api.codearts.accountsList(),
        api.groups.sharedList().catch(() => [] as GroupView[]),
        // 今日签到结果：按账号去重取优先级最高状态（success > already > fail）
        api.codearts
          .checkinResults(1)
          .then(dedupTodayStatus)
          .catch(() => new Map<string, CodeartsCheckinRecord>()),
      ]);
      setAccounts(accs);
      setGroups(gs);
      setTodayStatus(today);
    } catch (err) {
      pushToast('error', `读取账号失败：${String(err)}`);
    } finally {
      setLoading(false);
    }
    void refreshTags();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshTags]);

  useEffect(() => {
    void refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // OAuth 进度/终态事件（浏览器授权；docker 无回环回调，终态经 submit_code 粘贴通道）
  useEffect(() => {
    let disposed = false;
    let unprog: (() => void) | undefined;
    let undone: (() => void) | undefined;
    void Promise.all([
      listen<{ stage: string; message: string; auth_url?: string | null }>(
        'codearts-oauth-progress',
        (e) => {
          if (disposed) return;
          setOauthMsg(e.payload.message || '正在处理…');
          if (e.payload.auth_url) setOauthUrl(e.payload.auth_url);
          // manual 阶段 = 提示手动粘贴回调：弹出粘贴框
          if (e.payload.stage === 'manual') setPasteOpen(true);
        },
      ),
      listen<{ ok: boolean; id: string; name: string; message: string }>(
        'codearts-oauth-done',
        (e) => {
          if (disposed) return;
          const p = e.payload;
          setOauthRunning(false);
          // 手动粘贴路径的终态 toast 由 submitPasteCode 出（文案更精确、RT 断连时也有
          // 反馈）；此处只做状态复位与刷新，防双 toast（1.7.0 审查修复）
          if (pasteDoneRef.current) {
            pasteDoneRef.current = false;
          } else if (p.ok) {
            pushToast('success', `CodeArts 登录成功：${p.name || p.id}`);
          } else {
            pushToast('error', `CodeArts 登录失败：${p.message}`);
          }
          if (p.ok) {
            void refresh();
          }
        },
      ),
    ]).then(([a, b]) => {
      if (disposed) { a(); b(); return; }
      unprog = a; undone = b;
    });
    // OAuth 事件监听（progress/done）与看门狗拆成两个 effect：监听器挂载一次；
    // 看门狗仅在 oauthRunning 会话进行中启动（见下方 effect）
    return () => {
      disposed = true;
      unprog?.(); undone?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 5 分钟看门狗：会话卡住时解除运行态并取消后端登录会话（MANUAL_SESSION 复位，
  // 否则残留会话与下一次登录互斥）；仅在 OAuth 会话进行中（oauthRunning）才启动
  // 计时，避免页面挂载 5 分钟后无条件取消——会误杀用户第 4 分钟才发起、
  // 或华为云授权页停留超 5 分钟的会话
  useEffect(() => {
    if (!oauthRunning) return;
    const timer = window.setTimeout(() => {
      setOauthRunning(false);
      void api.codearts.oauthCancel().catch(() => { /* 看门狗尽力而为 */ });
    }, 300_000);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [oauthRunning]);

  const startOAuth = async () => {
    pasteDoneRef.current = false;
    setOauthRunning(true);
    setOauthMsg('正在启动华为云授权…');
    setOauthUrl('');
    try {
      const url = await api.codearts.oauthLogin();
      setOauthUrl(url);
      // docker 无回环回调服务器：手动粘贴回调为唯一完成通道——拿到授权页后直接
      // 弹出粘贴框，并在用户点击手势内 window.open 打开授权页（Web 化替代桌面
      // 系统浏览器自动打开；pop-up 拦截时用户可点弹框内链接手动进入）
      setPasteOpen(true);
      if (url) window.open(url, '_blank', 'noopener');
    } catch (err) {
      setOauthRunning(false);
      pushToast('error', `启动 OAuth 失败：${String(err)}`);
    }
  };

  const cancelOAuth = async () => {
    try { await api.codearts.oauthCancel(); } catch { /* 忽略 */ }
    setOauthRunning(false);
  };

  // 手动粘贴提交：整段回调 URL 或裸授权码换取凭据入池（唯一完成通道）
  const submitPasteCode = async () => {
    const code = pasteCode.trim();
    if (!code) {
      pushToast('warn', '请粘贴浏览器地址栏中的完整回调链接或授权码');
      return;
    }
    setPasteBusy(true);
    pasteDoneRef.current = true;
    try {
      await api.codearts.oauthSubmitCode(code);
      setPasteOpen(false);
      setPasteCode('');
      pushToast('success', 'CodeArts 登录成功（手动粘贴）');
      void refresh();
    } catch (err) {
      // 后端材料一次性（slot.take 先于校验消费）：失败后粘贴框内的重试必然
      // 报「没有待粘贴的登录会话」，须引导用户重新点登录发起完整流程
      pushToast('error', `粘贴换取失败：${String(err)}——请重新点击「登录」后再粘贴`);
      setPasteOpen(false);
      setPasteCode('');
    } finally {
      setPasteBusy(false);
    }
  };

  // 行内「重新登录」：复用 startOAuth（同账号 OAuth 重登会覆盖凭据并清除需重登徽标）
  const reloginOAuth = () => {
    setPasteOpen(false);
    void startOAuth();
  };

  const importAccount = async () => {
    const ak = impAk.trim();
    const sk = impSk.trim();
    if (!ak || !sk) {
      pushToast('warn', 'AK 与 SK 均不能为空');
      return;
    }
    setImporting(true);
    try {
      const v = await api.codearts.accountImportAkSk(impName.trim() || undefined, ak, sk, impGroup);
      pushToast('success', `账号已导入：${v.name || v.id}`);
      closeImport();
      void refresh();
    } catch (err) {
      pushToast('error', `导入失败：${String(err)}`);
    } finally {
      setImporting(false);
    }
  };

  // 关闭录入弹框：SK/AK 等同密码，一并清空输入残留
  const closeImport = () => {
    setShowImport(false);
    setImpName('');
    setImpAk('');
    setImpSk('');
    setImpGroup(null);
  };

  const openEdit = (a: CodeartsAccountView) => {
    setEditing(a);
    setEditName(a.name || '');
    setEditNote(a.note || '');
    setEditGroup(a.group_id);
  };

  const saveEdit = async () => {
    if (!editing || editBusy) return;
    setEditBusy(true);
    try {
      await api.codearts.accountSave(editing.id, editName.trim() || undefined, editNote, editGroup);
      pushToast('success', '已保存');
      setEditing(null);
      void refresh();
    } catch (err) {
      pushToast('error', `保存失败：${String(err)}`);
    } finally {
      setEditBusy(false);
    }
  };

  const confirmRemove = async () => {
    if (!confirmTarget) return;
    setConfirmBusy(true);
    try {
      await api.codearts.accountRemove(confirmTarget.account.id);
      pushToast('success', '已移除账号');
      setConfirmTarget(null);
      void refresh();
    } catch (err) {
      pushToast('error', `移除失败：${String(err)}`);
    } finally {
      setConfirmBusy(false);
    }
  };

  // 批量删除：单项失败不阻断其余；成功项从选中集合移除，失败项保留可重试
  const confirmBatchDelete = async () => {
    if (batchBusy || selectedAccounts.length === 0) return;
    setBatchBusy(true);
    try {
      const outcome = await runBatch(selectedAccounts, (a) => a.id, async (a) => {
        await api.codearts.accountRemove(a.id);
      });
      setSelectedIds((prev) => {
        const next = new Set(prev);
        outcome.succeeded.forEach((id) => next.delete(id));
        return next;
      });
      void refresh();
      setBatchDeleteOpen(false);
      if (outcome.failed.length === 0) {
        pushToast('success', `已删除 ${outcome.succeeded.length} 个账号`);
      } else {
        pushToast(
          'warn',
          `已删除 ${outcome.succeeded.length} 个账号，${outcome.failed.length} 个失败；失败项仍保持选中可重试`,
        );
      }
    } finally {
      setBatchBusy(false);
    }
  };

  // ── 导出 / 导入 ──────────────────────────────────────────────────────────

  const exportAccounts = () => {
    if (accounts.length === 0) {
      pushToast('warn', '没有账号可导出');
      return;
    }
    // 导出文件恒含明文 AK/SK，先强确认（禁 window.confirm）
    setExportIds(null);
    setExportConfirming(true);
  };

  const exportSelectedAccounts = () => {
    if (selectedAccounts.length === 0) {
      pushToast('warn', '请先勾选要导出的账号');
      return;
    }
    setExportIds(selectedAccounts.map((a) => a.id));
    setExportConfirming(true);
  };

  const doExportAccounts = async () => {
    setExportConfirming(false);
    const ids = exportIds;
    const requestedCount = ids?.length ?? accounts.length;
    setExporting(true);
    try {
      const payload = await api.codearts.accountsExport(ids ?? undefined);
      // 导出计数以载荷实际条数为准（对齐 Buddy 页口径）：陈旧选中集里账号
      // 已被他端删除时后端按 ids 过滤，请求时快照数会高估；载荷形态异常回退请求数
      const count = Array.isArray(payload?.accounts) ? payload.accounts.length : requestedCount;
      const content = JSON.stringify(payload, null, 2);
      // 本地时间戳（toISOString 是 UTC，北京时间晚上导出文件名会「早一天」）：
      // YYYYMMDD-HHmmss 本地时区格式化
      const now = new Date();
      const p2 = (n: number) => String(n).padStart(2, '0');
      const fileStamp = `${now.getFullYear()}${p2(now.getMonth() + 1)}${p2(now.getDate())}-${p2(now.getHours())}${p2(now.getMinutes())}${p2(now.getSeconds())}`;
      // Web 版导出：Blob 触发浏览器下载（桌面版 save 对话框 + writeTextFile 为 OS 专属，docker 不含）
      const blob = new Blob([content], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `codearts-accounts${ids ? '-selected' : ''}-${fileStamp}.json`;
      a.click();
      // 延迟回收 blob URL：click() 后立即 revoke 可能中断部分浏览器对 blob 的异步读取
      setTimeout(() => URL.revokeObjectURL(url), 1_000);
      pushToast('success', `已导出 ${count} 个账号（含明文 AK/SK，请妥善保管）`);
      if (ids) clearSelection();
    } catch (err) {
      pushToast('error', `导出失败：${String(err)}`);
    } finally {
      setExporting(false);
    }
  };

  const importAccounts = async () => {
    // Web 版导入：隐藏 file input 触发系统选择框，FileReader 读文本（桌面版 open
    // 对话框 + readTextFile 为 OS 专属，docker 不含）
    importFileRef.current?.click();
  };

  const onImportFilePicked = async (file: File | undefined) => {
    if (!file || fileImporting) return;
    setFileImporting(true);
    try {
      const content = await file.text();
      // 先解析预览，再由用户勾选确认后按索引导入
      const preview = await api.codearts.importPreview(content);
      if (preview.total === 0) {
        pushToast('warn', '导入文件中没有账号，请核对文件内容');
        return;
      }
      setImportContent(content);
      setImportPreviewData(preview);
      // 默认勾选：池中不存在且带凭据的账号
      setImportSelected(
        new Set(preview.accounts.filter((a) => !a.exists && a.has_credential).map((a) => a.index)),
      );
    } catch (err) {
      pushToast('error', `读取导入文件失败：${String(err)}`);
    } finally {
      setFileImporting(false);
    }
  };

  const toggleImportItem = (index: number) => {
    setImportSelected((prev) => {
      const next = new Set(prev);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  };

  const confirmImport = async () => {
    if (!importPreviewData || fileImporting) return;
    const only = [...importSelected];
    if (only.length === 0) {
      pushToast('warn', '请至少勾选一个要导入的账号');
      return;
    }
    setFileImporting(true);
    try {
      const report = await api.codearts.importAccounts(importContent, only);
      const skippedTail = report.skipped_names.length
        ? `（${report.skipped_names.join('、')}）`
        : '';
      pushToast(
        'success',
        `导入完成：新增 ${report.added} 个账号，跳过 ${report.skipped} 个${skippedTail}${
          report.groups_added ? `，新增分组 ${report.groups_added} 个` : ''
        }`,
      );
      setImportPreviewData(null);
      setImportContent('');
      void refresh();
    } catch (err) {
      pushToast('error', `导入失败：${String(err)}`);
    } finally {
      setFileImporting(false);
    }
  };

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="CodeArts · 账号管理"
        desc="华为云 OAuth 登录 / AK/SK 手工录入 · 改名/备注/分组/标签 · 今日签到状态"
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
            <button onClick={() => void refresh()} className="btn-outline" disabled={loading}>
              <RefreshCw size={15} className={loading ? 'animate-spin' : ''} /> 刷新
            </button>
            <button className="btn-outline" onClick={() => void startOAuth()} disabled={oauthRunning}>
              <KeyRound size={15} /> OAuth 登录
            </button>
            <button
              className="btn-outline"
              onClick={() => void renewCredentials()}
              disabled={renewing}
              title="立即执行一轮 OAuth 凭据续期（临期账号提前换新；调度间隔之外的按需兜底）"
            >
              {renewing ? <Loader2 size={15} className="animate-spin" /> : <ShieldCheck size={15} />} 刷新凭据
            </button>
            {/* 录入 AK/SK 与其他操作按钮统一 outline 风格（primary 仅保留弹框主操作） */}
            <button className="btn-outline" onClick={() => setShowImport(true)}>
              <UserPlus size={15} /> 录入 AK/SK
            </button>
            <button
              className="btn-outline"
              onClick={() => {
                setTagsOpen(true);
                void refreshTags();
              }}
              title="管理账号标签（各池共享）"
            >
              <Tags size={15} /> 标签管理
            </button>
            <button
              className="btn-outline"
              onClick={() => exportAccounts()}
              disabled={exporting}
              title="导出所有账号为 JSON 文件（含明文凭据）"
            >
              {exporting ? <Loader2 size={15} className="animate-spin" /> : <Download size={15} />}{' '}
              导出账号
            </button>
            <button
              className={fileImporting ? 'btn-outline cursor-not-allowed opacity-60' : 'btn-outline'}
              onClick={() => void importAccounts()}
              disabled={fileImporting}
              title="从导出的 JSON 文件导入账号（预览勾选，自动去重）"
            >
              {fileImporting ? <Loader2 size={15} className="animate-spin" /> : <Upload size={15} />}{' '}
              导入账号
            </button>
            <button
              className="btn-outline"
              onClick={() => {
                setGroupOpen(true);
                // 池来源徽标：共享分组各池成员并集按前缀统计
                setPoolBadges(computePoolBadges(groups));
              }}
              title="管理账号分组（各池共享）"
            >
              <Tags size={15} /> 分组管理
            </button>
          </>
        }
      />

      {accounts.length === 0 ? (
        loading ? (
          <div className="flex items-center justify-center gap-2 py-12 text-sm text-slate-400">
            <Loader2 size={16} className="animate-spin" /> 加载中…
          </div>
        ) : (
          <div className="mt-5">
            <EmptyState
              icon={<Users size={26} />}
              title="暂无 CodeArts 账号"
              hint="点击右上角「OAuth 登录」在浏览器授权（推荐，凭据自动续期），或「录入 AK/SK」手工入池；已备份过账号可直接「导入账号」。"
            />
          </div>
        )
      ) : (
        <>
          {/* 分组筛选（对齐 Trae 账号管理：全部 / 未分组 / 各分组） */}
          <div className="mb-3 mt-5 flex flex-wrap items-center gap-2 text-sm">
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
                {g.name} ({accounts.filter((a) => a.group_id === g.id).length})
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

          <div
            className="card overflow-x-auto"
            role="region"
            aria-label="CodeArts 账号列表"
            tabIndex={0}
          >
            {filtered.length === 0 ? (
              <div className="p-6">
                <EmptyState
                  icon={<Users size={26} />}
                  title={filter === 'all' ? '暂无 CodeArts 账号' : '此分组下没有账号'}
                  hint="可通过右上角「OAuth 登录」「录入 AK/SK」添加，或调整分组筛选。"
                />
              </div>
            ) : (
          <table className="w-full min-w-[900px] text-sm">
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
                <th scope="col" className="px-4 py-2 text-left">AK</th>
                <th scope="col" className="px-4 py-2 text-left">分组</th>
                <th scope="col" className="px-4 py-2 text-left">标签</th>
                <th scope="col" className="px-4 py-2 text-left">凭证</th>
                <th scope="col" className="px-4 py-2 text-left">今日签到状态</th>
                <th scope="col" className="px-4 py-2 text-right">积分余额</th>
                <th scope="col" className="px-4 py-2 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              {filtered.map((a) => (
                <tr key={a.id} className="row-hover border-t border-slate-200 dark:border-zinc-800">
                  <td className="px-4 py-3">
                    <input
                      type="checkbox"
                      aria-label={`选择账号 ${a.name || a.id}`}
                      checked={selectedIds.has(a.id)}
                      onChange={() => toggleSelection(a.id)}
                      className="h-4 w-4 cursor-pointer"
                    />
                  </td>
                  <td className="px-4 py-3">
                    <div className="font-medium">{a.name || a.id}</div>
                    <div className="text-xs text-slate-400">{[a.id, a.note].filter(Boolean).join(' · ')}</div>
                  </td>
                  <td className="px-4 py-3 font-mono text-xs text-slate-500">{a.ak_masked || '—'}</td>
                  <td className="px-4 py-3">
                    <GroupSelect
                      value={a.group_id}
                      groups={groups}
                      onChange={(gid) => {
                        void api.codearts
                          .accountSave(a.id, undefined, undefined, gid)
                          .then(() => {
                            setAccounts((prev) =>
                              prev.map((x) => (x.id === a.id ? { ...x, group_id: gid ?? '' } : x)),
                            );
                            pushToast('success', '分组已调整');
                          })
                          .catch((err) => pushToast('error', `分组调整失败：${String(err)}`));
                      }}
                    />
                  </td>
                  <td className="px-4 py-3">
                    <TagChips
                      tagIds={tagMap[a.id]}
                      allTags={tags}
                      onEdit={() => setTagEditing(a)}
                    />
                  </td>
                  <td className="px-4 py-3">
                    <div className="flex flex-col gap-1">
                      <div className="flex items-center gap-1">
                        <Badge tone={a.has_credential ? 'green' : 'red'}>
                          {a.has_credential ? '已录入' : '无凭证'}
                        </Badge>
                        {/* 凭证来源徽标：manual=手工 AK/SK / oauth=浏览器授权（老后端缺省不显示） */}
                        {a.credential_source === 'oauth' && (
                          <Badge tone="brand" title="华为云浏览器授权登录（自动续期）">
                            OAuth
                          </Badge>
                        )}
                        {a.credential_source === 'manual' && (
                          <Badge tone="slate" title="手工录入的长期 AK/SK">
                            AK/SK
                          </Badge>
                        )}
                      </div>
                      {/* OAuth 凭据到期/续期状态（cred_expires_at 为 Unix 秒） */}
                      {a.credential_source === 'oauth' && a.cred_expires_at ? (
                        <span
                          className={cn(
                            'text-xs',
                            credExpiring(a.cred_expires_at) ? 'text-amber-500' : 'text-slate-400',
                          )}
                          title={
                            credExpiring(a.cred_expires_at)
                              ? '凭据即将到期，将在下次任务时自动续期'
                              : '凭据有效期至（到期前自动续期）'
                          }
                        >
                          {fmtCredExpiry(a.cred_expires_at)}
                        </span>
                      ) : null}
                      {a.needs_relogin && (
                        <span
                          className="inline-flex items-center gap-1 text-xs text-amber-500"
                          title={a.relogin_reason || 'OAuth 凭据已失效，请重新登录'}
                        >
                          <AlertTriangle size={12} /> 需重新登录
                        </span>
                      )}
                    </div>
                  </td>
                  {/* 今日签到状态：来自当日签到结果（success/already/fail），无记录 = 未签 */}
                  <td className="px-4 py-3">
                    {(() => {
                      const rec = todayStatus.get(a.id);
                      if (!rec) return <span className="text-xs text-slate-400">未签</span>;
                      if (rec.status === 'success') return <Badge tone="green">签到成功</Badge>;
                      if (rec.status === 'already') return <Badge tone="brand">已签到</Badge>;
                      return (
                        <span
                          className="inline-flex items-center gap-1 text-xs text-rose-500"
                          title={rec.message || '签到失败'}
                        >
                          <AlertTriangle size={12} /> 签到失败
                        </span>
                      );
                    })()}
                  </td>
                  <td className="px-4 py-3 text-right tabular-nums text-xs">
                    {a.credits_balance != null ? a.credits_balance.toLocaleString() : '-'}
                  </td>
                  <td className="px-4 py-3 text-right">
                    <div className="flex justify-end gap-1">
                      {/* 行内重登：仅 OAuth 来源或需重登账号显示。
                          注意：启动的是全局 OAuth 登录流程，覆盖哪个账号取决于
                          浏览器当前登录的华为云账号（后端按本次登录返回的 user_id
                          匹配已有账号，未命中则新增）——与本行账号不一致时不会覆盖本行 */}
                      {(a.needs_relogin || a.credential_source === 'oauth') && (
                        <button
                          className="btn-ghost !px-2 !py-1 text-xs text-amber-600 dark:text-amber-400"
                          title="发起华为云浏览器授权登录（覆盖浏览器当前登录账号的凭据并清除需重登标记；若浏览器登录的不是本行账号，将落到对应账号或新增）"
                          onClick={reloginOAuth}
                        >
                          <LogIn size={14} /> 重登
                        </button>
                      )}
                      <button
                        className="btn-ghost !px-2 !py-1 text-xs"
                        title="改名/备注"
                        onClick={() => openEdit(a)}
                      >
                        <Pencil size={14} /> 编辑
                      </button>
                      <button
                        className="btn-ghost !px-2 !py-1 text-xs text-rose-500"
                        title="移除账号"
                        onClick={() => setConfirmTarget({ kind: 'remove', account: a })}
                      >
                        <Trash2 size={14} /> 移除
                      </button>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
            )}
          </div>
        </>
      )}

      {/* AK/SK 录入弹框 */}
      <Modal
        open={showImport}
        onClose={closeImport}
        title="录入 CodeArts AK/SK"
        footer={
          <>
            <button className="btn-outline" onClick={closeImport} disabled={importing}>
              取消
            </button>
            <button className="btn-primary" onClick={() => void importAccount()} disabled={importing}>
              {importing ? <Loader2 size={15} className="animate-spin" /> : <KeyRound size={15} />} 导入
            </button>
          </>
        }
      >
        <div className="space-y-3">
          <label className="block">
            <span className="text-xs text-slate-500">名称（可选）</span>
            <input
              className="input mt-1 w-full"
              value={impName}
              onChange={(e) => setImpName(e.target.value)}
              placeholder="如：主账号"
            />
          </label>
          <label className="block">
            <span className="text-xs text-slate-500">Access Key（AK）</span>
            <input
              className="input mt-1 w-full font-mono text-xs"
              value={impAk}
              onChange={(e) => setImpAk(e.target.value)}
              placeholder="华为云 Access Key"
              autoComplete="off"
            />
          </label>
          <label className="block">
            <span className="text-xs text-slate-500">Secret Key（SK，仅提交一次，加密落库）</span>
            <input
              type="password"
              className="input mt-1 w-full font-mono text-xs"
              value={impSk}
              onChange={(e) => setImpSk(e.target.value)}
              placeholder="华为云 Secret Key"
              autoComplete="off"
            />
          </label>
          <label className="block">
            <span className="text-xs text-slate-500">分组（可选）</span>
            <div className="mt-1">
              <GroupSelect value={impGroup} groups={groups} onChange={setImpGroup} />
            </div>
          </label>
        </div>
      </Modal>

      {/* 编辑弹框（改名/备注/分组） */}
      <Modal
        open={!!editing}
        onClose={() => setEditing(null)}
        title="编辑账号"
        footer={
          <>
            <button className="btn-outline" onClick={() => setEditing(null)} disabled={editBusy}>
              取消
            </button>
            <button className="btn-primary" onClick={() => void saveEdit()} disabled={editBusy}>
              {editBusy ? <Loader2 size={15} className="animate-spin" /> : null} 保存
            </button>
          </>
        }
      >
        <div className="space-y-3">
          <label className="block">
            <span className="text-xs text-slate-500">名称</span>
            <input
              className="input mt-1 w-full"
              value={editName}
              onChange={(e) => setEditName(e.target.value)}
            />
          </label>
          <label className="block">
            <span className="text-xs text-slate-500">备注</span>
            <input
              className="input mt-1 w-full"
              value={editNote}
              onChange={(e) => setEditNote(e.target.value)}
            />
          </label>
          <label className="block">
            <span className="text-xs text-slate-500">分组</span>
            <div className="mt-1">
              <GroupSelect value={editGroup} groups={groups} onChange={setEditGroup} />
            </div>
          </label>
        </div>
      </Modal>

      {/* 移除确认弹框（禁 window.confirm） */}
      <Modal
        open={!!confirmTarget}
        onClose={() => setConfirmTarget(null)}
        title="确认移除账号"
        footer={
          <>
            <button className="btn-outline" onClick={() => setConfirmTarget(null)} disabled={confirmBusy}>
              取消
            </button>
            <button className="btn-danger" onClick={() => void confirmRemove()} disabled={confirmBusy}>
              {confirmBusy ? <Loader2 size={15} className="animate-spin" /> : null} 确认移除
            </button>
          </>
        }
      >
        <p className="text-sm">
          确认移除「{confirmTarget?.account.name || confirmTarget?.account.id}」？移除后需重新登录或录入 AK/SK 才能使用。
        </p>
      </Modal>

      {/* 批量删除确认弹框（禁 window.confirm） */}
      <BatchDeleteConfirmModal
        open={batchDeleteOpen}
        names={selectedAccounts.map((a) => a.name || a.id)}
        busy={batchBusy}
        onClose={() => setBatchDeleteOpen(false)}
        onConfirm={() => void confirmBatchDelete()}
      />

      {/* 导出明文凭据确认弹框（禁 window.confirm） */}
      <Modal
        open={exportConfirming}
        onClose={() => setExportConfirming(false)}
        title="确认导出明文凭证"
        footer={
          <>
            <button className="btn-outline" onClick={() => setExportConfirming(false)}>取消</button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              onClick={() => void doExportAccounts()}
            >
              我已知晓风险，继续导出
            </button>
          </>
        }
      >
        <div className="space-y-3 text-sm">
          <div>
            即将导出 {exportIds?.length ?? accounts.length} 个账号，文件包含明文 AK/SK 与 OAuth 续期材料（等同密码）。
          </div>
          <div className="flex items-start gap-2 rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-300">
            <ShieldAlert size={14} className="mt-0.5 shrink-0" />
            <span>仅应在可信环境用于账号迁移，导出后请妥善保管，切勿通过不可信渠道传输。</span>
          </div>
        </div>
      </Modal>

      {/* 导入预览（勾选后按索引导入）。关闭时清空 importContent（2026-12-01
          移植 main 98d6c44f）：textarea 里残留的是含明文 AK/SK 的导入原文，
          不应在弹层关闭后继续驻留内存/界面 */}
      <Modal
        open={!!importPreviewData}
        onClose={() => {
          setImportPreviewData(null);
          setImportContent('');
        }}
        title="导入预览"
        size="lg"
        footer={
          <>
            <button
              onClick={() => {
                setImportPreviewData(null);
                setImportContent('');
              }}
              className="btn-ghost"
            >
              取消
            </button>
            <button onClick={() => void confirmImport()} disabled={fileImporting} className="btn-primary">
              {fileImporting ? '导入中…' : `导入所选（${importSelected.size}）`}
            </button>
          </>
        }
      >
        {importPreviewData && (
          <div className="space-y-3">
            <div className="flex flex-wrap items-center gap-2 text-xs text-slate-500 dark:text-slate-400">
              <span>
                共 {importPreviewData.total} 个账号，已在账号池{' '}
                {importPreviewData.accounts.filter((a) => a.exists).length} 个
              </span>
              {importPreviewData.new_groups.length > 0 && (
                <span className="text-violet-600 dark:text-violet-300">
                  将新增分组：{importPreviewData.new_groups.map((g) => g.name).join('、')}
                </span>
              )}
              <button
                onClick={() =>
                  setImportSelected(
                    new Set(
                      importPreviewData.accounts.filter((a) => !a.exists).map((a) => a.index),
                    ),
                  )
                }
                className="ml-auto text-sky-600 hover:underline dark:text-sky-400"
              >
                全选未存在
              </button>
            </div>
            <div className="max-h-80 space-y-1.5 overflow-y-auto pr-1">
              {importPreviewData.accounts.map((a) => (
                <label
                  key={a.index}
                  className={`flex cursor-pointer items-center gap-2.5 rounded-lg border px-3 py-2 text-sm transition ${
                    importSelected.has(a.index)
                      ? 'border-sky-300 bg-sky-50 dark:border-sky-500/40 dark:bg-sky-500/10'
                      : 'border-slate-200 hover:bg-slate-50 dark:border-slate-700 dark:hover:bg-slate-800/60'
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={importSelected.has(a.index)}
                    onChange={() => toggleImportItem(a.index)}
                    className="h-4 w-4 accent-sky-500"
                  />
                  <span className="min-w-0 flex-1 truncate font-medium">{a.name || a.id}</span>
                  <span className="shrink-0 font-mono text-xs text-slate-400">{a.ak_masked || '—'}</span>
                  {a.credential_source === 'oauth' && <Badge tone="blue">OAuth</Badge>}
                  {a.exists ? (
                    <Badge tone="amber">已存在</Badge>
                  ) : a.has_credential ? (
                    <Badge tone="green">可导入</Badge>
                  ) : (
                    <Badge tone="slate">无凭据</Badge>
                  )}
                </label>
              ))}
            </div>
            <p className="text-xs text-slate-400">
              默认勾选未在账号池中且带凭据的账号；已存在账号按 id 去重，重复导入不会新增。
            </p>
          </div>
        )}
      </Modal>

      {/* 分组管理（各池共享分组） */}
      <GroupsModal
        open={groupOpen}
        onClose={() => setGroupOpen(false)}
        groups={groups}
        poolBadges={poolBadges}
        onCreate={async (name, color) => {
          try {
            await api.groups.sharedCreate(name, color);
            await refresh();
            pushToast('success', `分组「${name}」已创建`);
          } catch (err) {
            pushToast('error', `创建分组失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.groups.sharedUpdate(id, { name });
            await refresh();
            pushToast('success', `分组已重命名为「${name}」`);
          } catch (err) {
            pushToast('error', `重命名分组失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.groups.sharedUpdate(id, { color });
            await refresh();
            pushToast('success', '分组颜色已更新');
          } catch (err) {
            pushToast('error', `修改分组颜色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.groups.sharedRemove(id);
            await refresh();
            pushToast('info', '分组已删除，原成员已回落为未分组');
          } catch (err) {
            pushToast('error', `删除分组失败：${String(err)}`);
            throw err;
          }
        }}
      />

      {/* 使用帮助 */}
      <Modal
        open={helpOpen}
        onClose={() => setHelpOpen(false)}
        title="CodeArts 账号管理使用帮助"
        size="xl"
        bodyClass="max-h-[66.7vh] overflow-y-auto pr-1"
      >
        <div className="space-y-4 text-sm">
          <section className="rounded-lg border border-amber-200 bg-amber-50 p-3 dark:border-amber-700 dark:bg-amber-900/20">
            <h3 className="mb-1.5 flex items-center gap-1.5 font-semibold text-amber-700 dark:text-amber-300">
              <KeyRound size={15} /> 添加账号（两种方式）
            </h3>
            <ol className="ml-4 list-decimal space-y-1 text-xs leading-relaxed text-amber-800 dark:text-amber-200">
              <li>
                <b>OAuth 登录（推荐）</b>：点右上角「OAuth 登录」，在系统浏览器完成华为云授权，
                凭据自动写回并按需静默续期，无需手动复制任何密钥。
              </li>
              <li>
                <b>录入 AK/SK</b>：点「录入 AK/SK」填 Huawei Cloud Access Key / Secret Key
                （等同密码，仅提交一次，加密落库，页面只显示掩码）。适合使用长期密钥的场景。
              </li>
            </ol>
          </section>

          <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
            <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
              <Pencil size={15} className="text-amber-500" /> 编辑与分组
            </h3>
            <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
              账号行的「编辑」可改名称与备注；「分组」下拉可直接调整归属。分组为各池共享定义，
              点「分组管理」可新建/重命名/改色/删除，删除后组内账号自动回落为「未分组」。
            </p>
          </section>

          <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
            <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
              <Download size={15} className="text-amber-500" /> 导出账号
            </h3>
            <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
              「导出账号」将全部账号写入本地 JSON 备份，含明文 AK/SK 与 OAuth 续期材料——
              因为 OAuth 账号每次登录都会换新临时密钥，不含明文则无法迁移回同一条池记录。
              导出前必须二次确认风险弹框，请仅在可信环境使用并妥善保管文件。
            </p>
          </section>

          <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
            <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
              <Upload size={15} className="text-amber-500" /> 导入账号
            </h3>
            <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
              「导入账号」读取导出的 JSON，先展示预览（已存在 / 可导入 / 无凭据）并默认勾选
              未在池中且有凭据的账号，确认后按勾选导入。去重按账号 id：AK/SK 账号天然幂等，
              OAuth 账号沿用文件中的 id；文件中引用的分组会一并合并，未知分组则回落为未分组。
            </p>
          </section>

          <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
            <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
              <CalendarCheck size={15} className="text-amber-500" /> 今日签到状态
            </h3>
            <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
              「今日签到状态」列展示当日最近一次签到结果（成功 / 已签 / 失败 / 未签），
              失败时悬停可查看原因；批量手动签到请到「CodeArts · 签到」页执行。
            </p>
          </section>

          <section className="rounded-lg border border-sky-200 bg-sky-50 p-3 dark:border-sky-700 dark:bg-sky-900/20">
            <h3 className="mb-1 flex items-center gap-1.5 font-semibold text-sky-700 dark:text-sky-300">
              <AlertTriangle size={15} /> 需重新登录
            </h3>
            <p className="text-xs leading-relaxed text-sky-800 dark:text-sky-200">
              OAuth 凭据的续期材料被服务端拒绝时会标记「需重新登录」：重新点「OAuth 登录」授权同一
              华为云账号即可恢复（按 user_id/domain_id 稳定识别，不会产生重复账号）。
            </p>
          </section>
        </div>
      </Modal>

      {/* 标签管理（各池共享标签体系，与 Trae/Buddy/Qoder 账号页同款） */}
      <TagsModal
        open={tagsOpen}
        onClose={() => setTagsOpen(false)}
        tags={tags}
        onCreate={async (name, color) => {
          try {
            await api.tags.create(name, color);
            await refreshTags();
            pushToast('success', `标签「${name}」已创建`);
          } catch (err) {
            pushToast('error', `创建标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.tags.update(id, { name });
            await refreshTags();
            pushToast('success', '标签已重命名');
          } catch (err) {
            pushToast('error', `重命名标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.tags.update(id, { color });
            await refreshTags();
            pushToast('success', '标签颜色已更新');
          } catch (err) {
            pushToast('error', `修改标签颜色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.tags.remove(id);
            await refreshTags();
            pushToast('info', '标签已删除，所有账号的该标签绑定已一并清理');
          } catch (err) {
            pushToast('error', `删除标签失败：${String(err)}`);
            throw err;
          }
        }}
      />

      {/* 账号标签编辑（全量覆盖式提交；uid 为 CodeArts 池账号 id） */}
      <AccountTagsEditModal
        open={!!tagEditing}
        onClose={() => setTagEditing(null)}
        accountName={tagEditing?.name || tagEditing?.id || ''}
        tags={tags}
        selected={tagEditing ? (tagMap[tagEditing.id] ?? []) : []}
        onSave={async (tagIds) => {
          if (!tagEditing) return;
          await api.tags.setAccountTags(tagEditing.id, tagIds);
          setTagMap((prev) => ({ ...prev, [tagEditing.id]: tagIds }));
          pushToast('success', '标签已保存');
        }}
      />

      {/* 华为云 OAuth 授权进度（授权页已在新标签页打开，本弹框只展示状态，不抢占焦点） */}
      {oauthRunning && (
        <Modal
          open={oauthRunning}
          onClose={() => void cancelOAuth()}
          title="华为云授权登录"
        >
          <div className="space-y-3 text-sm">
            <div className="flex items-center gap-2 text-slate-600 dark:text-zinc-300">
              <Loader2 size={16} className="animate-spin" /> {oauthMsg || '正在等待浏览器授权…'}
            </div>
            <p className="text-xs text-slate-500 dark:text-zinc-400">
              已在新标签页打开华为云授权页。完成授权后，请把浏览器地址栏里的完整回调链接
              （或授权码）粘贴到弹出的「手动粘贴授权结果」输入框完成登录。
              若浏览器未自动打开，请手动访问下方链接：
            </p>
            {oauthUrl && (
              <a
                href={oauthUrl}
                target="_blank"
                rel="noreferrer"
                className="block break-all rounded border border-slate-200 p-2 text-xs text-brand-600 hover:underline dark:border-zinc-700 dark:text-brand-400"
              >
                {oauthUrl}
              </a>
            )}
            <div className="flex justify-end pt-2">
              <button className="btn-outline" onClick={() => void cancelOAuth()}>取消</button>
            </div>
          </div>
        </Modal>
      )}

      {/* 手动粘贴授权结果：docker 无回环回调服务器，粘贴回调 URL/授权码为唯一完成通道 */}
      <Modal open={pasteOpen} onClose={() => setPasteOpen(false)} title="手动粘贴授权结果">
        <div className="space-y-3 text-sm">
          <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            在浏览器完成华为云授权后，授权页会跳转到一个无法打开的地址
            （<code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">127.0.0.1:17389/?code=…</code>），
            把<b>浏览器地址栏里的完整链接</b>（或其中的授权码）粘贴到下方，即可完成登录。
          </p>
          <textarea
            className="h-24 w-full resize-none rounded-md border border-slate-300 bg-white p-2 font-mono text-xs outline-none focus:ring-1 focus:ring-brand-500 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
            placeholder="https://oidc.myhuaweicloud.com/… 或直接粘贴 code= 后面的授权码"
            value={pasteCode}
            onChange={(e) => setPasteCode(e.target.value)}
            autoFocus
          />
          <div className="flex items-center justify-end gap-2 pt-1">
            <button className="btn-outline" onClick={() => setPasteOpen(false)}>取消</button>
            <button
              className="btn-primary inline-flex items-center gap-1.5"
              disabled={pasteBusy || !pasteCode.trim()}
              onClick={() => void submitPasteCode()}
            >
              {pasteBusy ? <Loader2 size={14} className="animate-spin" /> : <ClipboardPaste size={14} />}
              完成登录
            </button>
          </div>
        </div>
      </Modal>

      {/* 导入文件选择（隐藏 input；选择后进入预览勾选流程） */}
      <input
        ref={importFileRef}
        type="file"
        accept=".json,application/json"
        className="hidden"
        onChange={(e) => {
          void onImportFilePicked(e.target.files?.[0]);
          e.target.value = ''; // 允许重复选择同一文件
        }}
      />
    </div>
  );
}
