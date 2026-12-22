import { useCallback, useEffect, useRef, useState } from 'react';
import {
  RefreshCw,
  Download,
  Upload,
  ScanSearch,
  Globe,
  ShieldAlert,
  KeyRound,
  Copy,
  Pencil,
  Trash2,
  Loader2,
  Coins,
  Users,
  HelpCircle,
  FolderCog,
  Tags,
  ArchiveRestore,
} from 'lucide-react';
import { useMemo } from 'react';
import PageHeader from '../../components/PageHeader';
import AccountSelectionBar from '../../components/AccountSelectionBar';
import BatchDeleteConfirmModal from '../../components/BatchDeleteConfirmModal';
import { Badge, EmptyState, Modal, Spinner } from '../../components/ui';
import { BuddyHelpModal } from './HelpModal';
import { GroupSelect } from '../accounts/GroupSelect';
import { GroupsModal, computePoolBadges } from '../accounts/GroupsModal';
import { TagChips } from '../accounts/TagSelect';
import { AccountTagsEditModal, TagsModal } from '../accounts/TagsModal';
import { PoolStatusBadge } from '../accounts/PoolStatusBadge';
import { usePoolStatus } from '../../hooks/usePoolStatus';
import { listen, api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { withMinDelay } from '../../lib/delay';
import { copyText } from '../../lib/clipboard';
import { runBatch } from '../../lib/batch';
import type {
  GroupView,
  TagView,
  WbCheckinRecord,
  WorkBuddyAccountView,
  WbCreditPackage,
  WbCreditsResult,
  WbOauthDone,
  WbOauthProgress,
  WbPoolAccountDiag,
} from '../../types';

/**
 * buddy-accounts 账号管理（§3.7.2，F-54/F-56/F-60/F-50/F-14）：
 * 列表式账号池（对齐 Trae 账号管理）+ 聚合迁移入口 + 积分包明细弹窗。
 */

function maskUid(uid: string): string {
  if (uid.length <= 14) return uid || '—';
  return `${uid.slice(0, 8)}…${uid.slice(-6)}`;
}

function fmtExpire(ts: number | null): string {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}/${String(d.getMonth() + 1).padStart(2, '0')}/${String(d.getDate()).padStart(2, '0')}`;
}

function tokenTone(ts: number | null): string {
  if (ts == null) return 'text-slate-400';
  const days = (ts * 1000 - Date.now()) / 86400000;
  if (days < 0) return 'text-rose-500';
  if (days < 1) return 'text-amber-500';
  return 'text-emerald-600 dark:text-emerald-400';
}

export default function BuddyAccounts() {
  const pushToast = useAppStore((s) => s.pushToast);
  // 运行期限流/冷却徽标（issue #178）：429 软冷却/积分耗尽硬冷却只在网关内存池，联表注入
  const poolStatus = usePoolStatus('wb');
  // 池禁用归因联表（issue #278 P0-2）：网关 note_error 的运行期禁用不回写 DB
  // （needs_relogin 快照看不到），「备用」徽标对 401 会话失效完全失明——
  // 轮询 wb_pool_diagnose 取禁用来源与归因，覆盖「备用」为「会话失效/上游限制」
  const [poolDiag, setPoolDiag] = useState<Map<string, WbPoolAccountDiag>>(new Map());
  useEffect(() => {
    let alive = true;
    const fetch = async () => {
      try {
        const list = await api.apiServer.wbPoolDiagnose();
        if (alive) setPoolDiag(new Map(list.map((d) => [d.uid, d])));
      } catch {
        // 网关未启动/查询失败：清空（禁用态随网关重启清零，不显示即正确语义）
        if (alive) setPoolDiag(new Map());
      }
    };
    void fetch();
    const id = setInterval(() => void fetch(), 3000);
    return () => {
      alive = false;
      clearInterval(id);
    };
  }, []);
  const [accounts, setAccounts] = useState<WorkBuddyAccountView[]>([]);
  const [helpOpen, setHelpOpen] = useState(false);
  const [credits, setCredits] = useState<Map<string, WbCreditPackage[]>>(new Map());
  // 今日签到状态（user_id → 最新一条记录；success/already=已签，fail=失败，无=未签）
  const [checkinMap, setCheckinMap] = useState<Map<string, WbCheckinRecord>>(new Map());
  const [loading, setLoading] = useState(false);
  const [importing, setImporting] = useState(false);
  const [scanPreview, setScanPreview] = useState<{ nickname: string; uid: string; exists: boolean; already_in_pool?: boolean } | null>(null);
  const [detailFor, setDetailFor] = useState<WorkBuddyAccountView | null>(null);
  const [deleteFor, setDeleteFor] = useState<WorkBuddyAccountView | null>(null);
  // 多选 / 分选批量导出 / 批量删除（按账号 id 选择，与 uid 区分）
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [exportIds, setExportIds] = useState<string[] | null>(null);
  const [batchDeleteOpen, setBatchDeleteOpen] = useState(false);
  const [batchBusy, setBatchBusy] = useState(false);
  const importFileRef = useRef<HTMLInputElement>(null);
  const [editFor, setEditFor] = useState<WorkBuddyAccountView | null>(null);
  const [editName, setEditName] = useState('');
  // P4 防风控：账号级独立出口代理（空 = 直连）
  const [editProxyUrl, setEditProxyUrl] = useState('');
  // OAuth 扫码（F-50）：事件驱动弹框（后端全流程，进度经 wb-oauth-progress / 结果 wb-oauth-done）
  const [oauthOpen, setOauthOpen] = useState(false);
  const [oauthStage, setOauthStage] = useState('');
  const [oauthMessage, setOauthMessage] = useState('');
  const [oauthAuthUrl, setOauthAuthUrl] = useState<string | null>(null);
  // 行内异步操作互斥（凭证续期 / 重新启用）：执行期间该行异步按钮禁用 + spinner
  const [rowOp, setRowOp] = useState<{ id: string; kind: 'refresh' | 'reenable' } | null>(null);
  // 各弹框确认按钮 pending 态（防连点重复触发）
  const [confirmImportBusy, setConfirmImportBusy] = useState(false);
  const [deleteBusy, setDeleteBusy] = useState(false);
  const [editBusy, setEditBusy] = useState(false);
  const [exportBusy, setExportBusy] = useState(false);
  // 含凭证导出的二次确认弹框（审查 P0-2；禁 window.confirm，红线）
  const [credExportConfirm, setCredExportConfirm] = useState(false);
  // 导入备份文件 pending（解析 + 入池期间顶部按钮禁用）
  const [importingBackup, setImportingBackup] = useState(false);
  // OAuth 流程 pending（发起 → done 事件/超时；期间顶部按钮禁用，弹框提前关闭仍监听结果）
  const [oauthBusy, setOauthBusy] = useState(false);
  // 已自动打开过的登录链接（防止重复 window.open）
  const autoOpenedRef = useRef<string | null>(null);
  // ---- 账号分组（对齐 Trae 账号管理）----
  const [wbGroups, setWbGroups] = useState<GroupView[]>([]);
  const [groupOpen, setGroupOpen] = useState(false);
  // ---- 共享标签（P1 需求③，三池通用；uid 键 = wb- 账号 id）----
  const [tagDefs, setTagDefs] = useState<TagView[]>([]);
  const [tagMap, setTagMap] = useState<Record<string, string[]>>({});
  const [tagsOpen, setTagsOpen] = useState(false);
  const [tagEditTarget, setTagEditTarget] = useState<WorkBuddyAccountView | null>(null);
  // 池来源徽标（需求①可选增强）：groupId → 在哪些池有成员
  const [poolBadges, setPoolBadges] = useState<Record<string, string[]>>({});
  const [filter, setFilter] = useState<string>('all');

  /** 分组列表重取（count/uids 由后端按账号 group_id 实时推导） */
  const reloadGroups = useCallback(() => {
    api.workbuddy.groups
      .list()
      .then(setWbGroups)
      .catch(() => {});
  }, []);

  /** 共享标签重取（定义 + 全量绑定映射） */
  const reloadTags = useCallback(() => {
    Promise.all([api.tags.list(), api.tags.map()])
      .then(([defs, map]) => {
        setTagDefs(defs);
        setTagMap(map);
      })
      .catch(() => {});
  }, []);

  /** 保存账号标签绑定（全量覆盖式） */
  const saveAccountTags = async (uid: string, ids: string[]) => {
    try {
      await api.tags.setAccountTags(uid, ids);
      reloadTags();
      pushToast('success', '标签已更新');
    } catch (err) {
      pushToast('error', `标签保存失败：${String(err)}`);
      throw err;
    }
  };

  // 分组过滤（对齐 Trae 账号管理）：all / ungrouped / 指定分组 id
  const filtered = useMemo(() => {
    if (filter === 'all') return accounts;
    if (filter === 'ungrouped') return accounts.filter((a) => !a.group_id);
    return accounts.filter((a) => a.group_id === filter);
  }, [accounts, filter]);

  // refreshSeqRef 序号守卫（对齐 BuddyApiService/BuddyAiApiService/QoderCheckin 范式）：
  // OAuth done 事件、导入/删除后的自动刷新与手动刷新可三方并发，乱序 resolve 时
  // 旧响应会覆盖新响应（刚导入的账号闪没）或提前解除 loading
  const refreshSeqRef = useRef(0);
  // 多选状态以账号 id 为准；切换分组/筛选时清空，避免跨列表误操作。
  const selectedAccounts = useMemo(
    () => accounts.filter((a) => selectedIds.has(a.id)),
    [accounts, selectedIds],
  );
  const allVisibleSelected = filtered.length > 0 && filtered.every((a) => selectedIds.has(a.id));
  const clearSelection = () => setSelectedIds(new Set());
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
  const changeFilter = (next: string) => {
    setFilter(next);
    setSelectedIds(new Set());
  };
  const openBatchDelete = () => {
    if (selectedAccounts.length > 0) setBatchDeleteOpen(true);
  };

  const refresh = useCallback(async () => {
    const seq = ++refreshSeqRef.current;
    setLoading(true);
    try {
      const accs = await api.workbuddy.accountsList();
      if (seq !== refreshSeqRef.current) return;
      setAccounts(accs);
      // 分组列表（失败静默：过滤 chips 缺失不阻断列表）
      reloadGroups();
      // 共享标签（失败静默：标签 chips 缺失不阻断列表）
      reloadTags();
      // 积分缓存查询（≥5min 缓存，失败不阻断列表展示）
      api.workbuddy
        .creditsFetch()
        .then((r: WbCreditsResult) => {
          if (seq !== refreshSeqRef.current) return;
          const m = new Map<string, WbCreditPackage[]>();
          for (const a of r.accounts) m.set(a.user_id, a.packages ?? []);
          setCredits(m);
          // 套餐回填发生在积分拉取链路（payment-type → edition_type，仅补空）：
          // 静默重取列表刷新会员套餐列（有新回填时才与原列表不同，无副作用）
          if (accs.some((a) => !a.edition_type)) {
            api.workbuddy
              .accountsList()
              .then((fresh) => {
                if (seq !== refreshSeqRef.current) return;
                setAccounts(fresh);
              })
              .catch(() => {});
          }
        })
        .catch(() => {
          if (seq !== refreshSeqRef.current) return;
          pushToast('warn', '积分缓存查询失败，积分包列为空');
        });
      // 今日签到状态（失败静默，不阻断列表）
      api.workbuddy
        .checkinResults(1)
        .then((recs: WbCheckinRecord[]) => {
          if (seq !== refreshSeqRef.current) return;
          const today = new Date();
          const todayStr = `${today.getFullYear()}-${String(today.getMonth() + 1).padStart(2, '0')}-${String(today.getDate()).padStart(2, '0')}`;
          const m = new Map<string, WbCheckinRecord>();
          for (const r of recs) {
            if (r.date !== todayStr) continue; // days=1 含昨日，仅保留今天
            if (!m.has(r.user_id)) m.set(r.user_id, r); // 接口返回新→旧序，首见 = 最新一条
          }
          setCheckinMap(m);
        })
        .catch(() => {
          if (seq !== refreshSeqRef.current) return;
          setCheckinMap(new Map());
          pushToast('warn', '今日签到状态查询失败');
        });
    } catch (err) {
      if (seq !== refreshSeqRef.current) return;
      pushToast('error', `读取账号失败：${String(err)}`);
    } finally {
      if (seq === refreshSeqRef.current) setLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  // OAuth 事件监听（F-50）：弹框打开或流程 pending 期间订阅；弹框提前关闭仍能收到结果提示
  useEffect(() => {
    if (!oauthOpen && !oauthBusy) return;
    const un1 = listen<WbOauthProgress>('wb-oauth-progress', (e) => {
      setOauthStage(e.payload.stage);
      setOauthMessage(e.payload.message);
      if (e.payload.auth_url) setOauthAuthUrl(e.payload.auth_url);
      // 自动打开登录页：服务端（容器）无 GUI 无法开浏览器，由前端代开新标签页。
      // 注：此处位于 SSE/WS 事件回调、非点击手势上下文（auth_url 由服务端后台线程
      // 产出，属 Web 桥架构的固有形态而非手势违规绕过）；被弹窗拦截时回退到弹框
      // 内的可点击链接 + 提示，功能闭环不受影响
      if (e.payload.auth_url && autoOpenedRef.current !== e.payload.auth_url) {
        autoOpenedRef.current = e.payload.auth_url;
        const w = window.open(e.payload.auth_url, '_blank', 'noopener');
        if (!w) pushToast('warn', '浏览器拦截了自动打开：请点击弹框中的登录链接完成登录');
      }
    });
    const un2 = listen<WbOauthDone>('wb-oauth-done', (e) => {
      setOauthBusy(false);
      if (e.payload.ok) {
        setOauthStage('success');
        setOauthMessage(e.payload.message);
        pushToast('success', e.payload.message);
        void refresh();
        setTimeout(() => setOauthOpen(false), 1200);
      } else {
        setOauthStage('error');
        setOauthMessage(e.payload.message);
      }
    });
    // 超时兜底：后端流程最长 300s；done 事件异常缺失时解除 pending，避免顶部按钮永久禁用
    const timer = oauthBusy
      ? setTimeout(() => {
          setOauthBusy(false);
          pushToast('warn', 'OAuth 登录超过 5 分钟未收到结果事件，已解除等待；结果请以账号列表为准');
        }, 310_000)
      : undefined;
    return () => {
      void un1.then((f) => f());
      void un2.then((f) => f());
      if (timer) clearTimeout(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [oauthOpen, oauthBusy]);

  // 发起 OAuth 扫码（服务端轮询 + 前端自动打开登录页 + 自动入池）
  const startOauth = async () => {
    setOauthBusy(true);
    setOauthStage('init');
    setOauthMessage('正在发起扫码登录…');
    setOauthAuthUrl(null);
    autoOpenedRef.current = null; // 新一轮流程允许重新自动打开
    setOauthOpen(true);
    try {
      await api.workbuddy.oauthLogin();
    } catch (err) {
      setOauthStage('error');
      setOauthMessage(String(err));
      setOauthBusy(false);
    }
  };

  // 复制 OAuth 登录链接：浏览器未自动打开 / 提示链接不完整时的手动兜底
  const copyOauthUrl = async () => {
    if (!oauthAuthUrl) return;
    if (await copyText(oauthAuthUrl)) {
      pushToast('success', '登录链接已复制到剪贴板');
    } else {
      pushToast('error', '复制登录链接失败：请手动选中链接复制');
    }
  };

  // 导入本机账号（F-04）：扫描 auth 文件 → 预览确认 → 入池
  const importFromAuth = async () => {
    setImporting(true);
    try {
      const scan = await withMinDelay(api.workbuddy.scanAuthFile(), 800);
      // 扫描成功但零条可导入（未登录 / 客户端退出登录后 auth 文件被清空，uid 为空或后端返回 null）：
      // 明确 warn 反馈并终止，不打开空预览弹框（Web/Docker 版需先在环境配置指定挂载的 auth 文件路径）
      if (!scan || !scan.uid) {
        pushToast(
          'warn',
          '未发现有效登录凭证：请先在 WorkBuddy / CodeBuddy 客户端登录；Docker / 远端部署请先在「环境配置 → 本机 auth 文件」指定挂载进容器的 auth 文件路径',
        );
        return;
      }
      // 旧后端仅回 exists=true（已在池中）→ 维持拦截；新后端另回 already_in_pool=true 时放行进入预览（保存将更新凭证）
      if (scan.exists && scan.already_in_pool !== true) {
        pushToast('info', `该账号已在池中（${scan.nickname || scan.id}）`);
        return;
      }
      setScanPreview({ nickname: scan.nickname, uid: scan.uid, exists: scan.exists, already_in_pool: scan.already_in_pool });
    } catch (err) {
      pushToast('error', `扫描 auth 文件失败：${String(err)}`);
    } finally {
      setImporting(false);
    }
  };

  const confirmImport = async () => {
    setConfirmImportBusy(true);
    try {
      const name = scanPreview?.nickname || undefined;
      const view = await withMinDelay(api.workbuddy.accountImportAuth(name), 1000);
      pushToast('success', `账号「${view.nickname || view.id}」已入池`);
      setScanPreview(null);
      await refresh();
    } catch (err) {
      pushToast('error', `导入失败：${String(err)}`);
    } finally {
      setConfirmImportBusy(false);
    }
  };

  const handleRefreshToken = async (a: WorkBuddyAccountView) => {
    setRowOp({ id: a.id, kind: 'refresh' });
    try {
      await withMinDelay(api.workbuddy.refreshToken(a.id, true), 1000);
      pushToast('success', `「${a.nickname || a.id}」凭证已续期`);
      await refresh();
    } catch (err) {
      pushToast('error', `续期失败：${String(err)}`);
    } finally {
      setRowOp(null);
    }
  };

  // 网关禁用账号「重新启用」（issue #278 P1-3）：先刷新凭证探测——上游认新 token
  // 才说明只是网关侧误禁，可安全复位；刷新失败（凭证真失效）则不碰池状态，
  // 把失败原因透给用户（重登 / 等风控解除）。成功后 3s 轮询自动恢复徽标
  const handleReenable = async (a: WorkBuddyAccountView) => {
    setRowOp({ id: a.id, kind: 'reenable' });
    try {
      await withMinDelay(api.workbuddy.refreshToken(a.id, true), 1000);
    } catch (err) {
      pushToast('error', `「${a.nickname || a.id}」凭证刷新失败，无法重新启用：${String(err)}`);
      setRowOp(null);
      return;
    }
    try {
      // 池条目键 = 账号表主键 id（wb-<hash>，wb_upstream_accounts uid=a.id），
      // 非 View.uid——与上方 poolStatus.get(a.id) 同口径（审查修复 issue #278）
      const ok = await api.apiServer.wbPoolReenable(a.id);
      pushToast(
        ok ? 'success' : 'info',
        ok
          ? `「${a.nickname || a.id}」已重新启用并恢复调度`
          : `「${a.nickname || a.id}」无需重新启用（未被网关禁用）`,
      );
    } catch (err) {
      pushToast('error', `重新启用失败：${String(err)}`);
    } finally {
      setRowOp(null);
    }
  };

  const handleDelete = (a: WorkBuddyAccountView) => {
    setDeleteFor(a);
  };

  const confirmBatchDelete = async () => {
    if (batchBusy || selectedAccounts.length === 0) return;
    setBatchBusy(true);
    try {
      const result = await runBatch(
        selectedAccounts,
        (a) => a.id,
        async (a) => {
          await api.workbuddy.accountRemove(a.id, false);
        },
      );
      // 只移除成功项；失败项保留选中，便于直接重试。
      setSelectedIds((prev) => {
        const next = new Set(prev);
        result.succeeded.forEach((id) => next.delete(id));
        return next;
      });
      try {
        await refresh();
      } catch (err) {
        pushToast('error', `账号已处理，但刷新列表失败：${String(err)}`);
      }
      setBatchDeleteOpen(false);
      if (result.failed.length > 0) {
        pushToast('warn', `批量删除完成：成功 ${result.succeeded.length} 个，失败 ${result.failed.length} 个；失败项仍保持选中`);
      } else {
        pushToast('info', `已删除 ${result.succeeded.length} 个账号`);
      }
    } catch (err) {
      pushToast('error', `批量删除失败：${String(err)}`);
    } finally {
      setBatchBusy(false);
    }
  };

  const confirmDelete = async () => {
    if (!deleteFor) return;
    setDeleteBusy(true);
    try {
      await withMinDelay(api.workbuddy.accountRemove(deleteFor.id, false), 1000);
      pushToast('info', '账号已删除');
      setDeleteFor(null);
      await refresh();
    } catch (err) {
      pushToast('error', `删除失败：${String(err)}`);
    } finally {
      setDeleteBusy(false);
    }
  };

  const handleEdit = (a: WorkBuddyAccountView) => {
    setEditFor(a);
    setEditName(a.nickname);
    setEditProxyUrl(a.proxy_url ?? '');
  };

  const confirmEdit = async () => {
    if (!editFor) return;
    setEditBusy(true);
    try {
      // proxyUrl 始终回传当前输入（空串=清空回直连；后端校验 http(s):// 前缀）
      await withMinDelay(api.workbuddy.accountSave(editFor.id, editName || undefined, undefined, editProxyUrl.trim()), 1000);
      setEditFor(null);
      await refresh();
      pushToast('success', '账号已更新');
    } catch (err) {
      pushToast('error', `更新失败：${String(err)}`);
    } finally {
      setEditBusy(false);
    }
  };

  // 导出（Web 简版一步导出）：固定含凭证副本（迁移必需），先弹确认弹框（审查 P0-2）
  const exportPool = () => {
    if (accounts.length === 0) {
      pushToast('warn', '没有账号可导出');
      return;
    }
    setExportIds(null);
    setCredExportConfirm(true);
  };

  const exportSelectedAccounts = () => {
    if (selectedAccounts.length === 0) {
      pushToast('warn', '请先勾选要导出的账号');
      return;
    }
    setExportIds(selectedAccounts.map((a) => a.id));
    setCredExportConfirm(true);
  };

  // 导出确认（F-46 扩展）：默认含凭证副本（迁移场景必需）。
  // 确认弹框执行器（审查 P0-2；禁 window.confirm，红线）
  const doExport = async () => {
    const ids = exportIds;
    const requestedCount = ids?.length ?? accounts.length;
    setCredExportConfirm(false);
    setExportBusy(true);
    try {
      const data = await withMinDelay(api.workbuddy.accountsExport(true, ids ?? undefined), 1000);
      const exportedCount = Array.isArray(data.accounts) ? data.accounts.length : requestedCount;
      const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `workbuddy_accounts_${ids ? 'selected_' : ''}${new Date().toISOString().slice(0, 10)}.json`;
      a.click();
      // 延迟回收 blob URL：click() 后立即 revoke 可能中断部分浏览器对 blob 的异步读取
      setTimeout(() => URL.revokeObjectURL(url), 1_000);
      pushToast(
        'success',
        `${ids ? '选中账号' : '账号池'}已导出 ${exportedCount} 个（含凭证，文件等同密码请妥善保管）`,
      );
      if (ids) setSelectedIds(new Set());
    } catch (err) {
      pushToast('error', `导出失败：${String(err)}`);
    } finally {
      setExportBusy(false);
    }
  };

  // 导入备份（F-46 扩展）：选择导出文件 → 解析入池（含凭证回写；已在池中的账号更新凭证）
  const importBackupFile = async (file: File) => {
    setImportingBackup(true);
    try {
      const text = await file.text();
      const payload = JSON.parse(text) as Record<string, unknown>;
      const r = await withMinDelay(api.workbuddy.accountsImport(payload), 1000);
      // 主结果：新增 N 个账号（+ 更新 M 个）；skipped 仅在后端确有跳过时提示（旧后端恒 0 保持兼容）
      const parts = [`新增 ${r.added} 个账号`];
      if (r.updated && r.updated > 0) parts.push(`更新 ${r.updated} 个`);
      if (r.skipped > 0) parts.push(`跳过 ${r.skipped}（已在池中）`);
      pushToast('success', `导入完成：${parts.join('、')}，带凭证 ${r.with_credentials}`);
      // 被拒绝条目（id + 原因）单独 warn 提示，最多列出前 3 条
      if (r.rejected && r.rejected.length > 0) {
        const head = r.rejected
          .slice(0, 3)
          .map((x) => `「${x.id}」${x.reason}`)
          .join('；');
        pushToast('warn', `${r.rejected.length} 条被拒绝导入：${head}${r.rejected.length > 3 ? '…' : ''}`);
      }
      await refresh();
    } catch (err) {
      pushToast('error', `导入失败：${String(err)}`);
    } finally {
      setImportingBackup(false);
    }
  };

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="Buddy · 账号管理"
        desc="多账号入池 · 切换登录 · 凭证续期"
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
            <button
              className="btn-outline"
              onClick={() => void startOauth()}
              disabled={oauthBusy}
              title={oauthBusy ? '扫码流程进行中…' : undefined}
            >
              <Globe size={15} /> OAuth登录
            </button>
            <button className="btn-outline" onClick={() => void importFromAuth()} disabled={importing}>
              {importing ? <Spinner /> : <ScanSearch size={15} />} 扫描本机账号
            </button>
            <button className="btn-outline" onClick={exportPool} disabled={accounts.length === 0}>
              <Download size={15} /> 导出账号
            </button>
            <button
              className="btn-outline"
              onClick={() => importFileRef.current?.click()}
              disabled={importingBackup}
              title={importingBackup ? '正在导入备份…' : undefined}
            >
              {importingBackup ? <Spinner /> : <Upload size={15} />} 导入账号
            </button>
            <input
              ref={importFileRef}
              type="file"
              accept=".json,application/json"
              className="hidden"
              onChange={(e) => {
                const f = e.target.files?.[0];
                if (f) void importBackupFile(f);
                e.target.value = '';
              }}
            />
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
              <FolderCog size={15} /> 分组管理
            </button>
            <button
              onClick={() => {
                reloadTags();
                setTagsOpen(true);
              }}
              className="btn-outline"
              title="管理共享标签（三池通用）"
            >
              <Tags size={15} /> 标签管理
            </button>
          </>
        }
      />

      {/* 分组过滤 chips（对齐 Trae 账号管理） */}
      {accounts.length > 0 && (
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
          {wbGroups.map((g) => (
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
      )}

      <AccountSelectionBar
        selectedCount={selectedAccounts.length}
        visibleCount={filtered.length}
        busy={batchBusy}
        onSelectAll={selectAllVisible}
        onClear={clearSelection}
        onExport={exportSelectedAccounts}
        onDelete={openBatchDelete}
      />

      {/* 账号列表（对齐 Trae 账号管理表格） */}
      {accounts.length === 0 ? (
        <div className="mt-5">
          <EmptyState
            icon={<Users size={26} />}
            title="暂无 WorkBuddy 账号"
            hint="点击上方「OAuth登录」或「扫描本机账号」将账号入池。注意：客户端退出登录后登录凭证已被清空，将无法导入，需先重新登录客户端。"
          />
        </div>
      ) : (
        <div className="mt-5 card overflow-x-auto" role="region" aria-label="Buddy 账号列表" tabIndex={0}>
          <table className="w-full min-w-[980px] text-sm">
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
                <th scope="col" className="px-4 py-2 text-left">会员套餐</th>
                <th scope="col" className="px-4 py-2 text-left">积分包</th>
                <th scope="col" className="px-4 py-2 text-right">可用积分</th>
                <th scope="col" className="px-4 py-2 text-left">token 到期</th>
                <th scope="col" className="px-4 py-2 text-left">签到状态</th>
                <th scope="col" className="px-4 py-2 text-left">状态</th>
                <th scope="col" className="px-4 py-2 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              {filtered.map((a) => {
                const pkgs = credits.get(a.id) ?? [];
                // 7 日内将过期（仍有剩余）的积分包 → 列表标记提示
                const nowSec = Math.floor(Date.now() / 1000);
                const soonestExpire = pkgs.reduce<number | null>((min, p) => {
                  if (p.expire_ts == null || p.remaining <= 0 || p.expire_ts <= nowSec) return min;
                  if (p.expire_ts > nowSec + 7 * 86400) return min;
                  return min == null ? p.expire_ts : Math.min(min, p.expire_ts);
                }, null);
                // 本行有异步操作执行中时，该行其余异步小按钮一并禁用（防连点/并发）
                const rowOpKind = rowOp && rowOp.id === a.id ? rowOp.kind : null;
                return (
                  <tr key={a.id} className="row-hover border-t border-slate-200 dark:border-zinc-800">
                    <td className="px-4 py-3">
                      <input
                        type="checkbox"
                        aria-label={`选择账号 ${a.nickname || a.id}`}
                        checked={selectedIds.has(a.id)}
                        onChange={() => toggleSelection(a.id)}
                        className="h-4 w-4 cursor-pointer"
                      />
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex items-center gap-1.5">
                        <span className="font-medium">{a.nickname || a.id}</span>
                        {a.is_current && <Badge tone="green">当前</Badge>}
                        {a.needs_relogin && (
                          <span title={a.relogin_reason} className="text-rose-500">
                            <ShieldAlert size={12} />
                          </span>
                        )}
                        {/* 运行期限流/冷却（issue #178）：网关内存池状态，无则不渲染。
                            池条目以内部账号 id（wb-<hash>）为键——wb_upstream_accounts
                            的 uid=a.id，而非真实用户 uuid（View.uid），勿用 a.uid 联表 */}
                        <PoolStatusBadge status={poolStatus.get(a.id)} />
                      </div>
                      <div className="font-mono text-xs text-slate-400">{maskUid(a.uid)}</div>
                    </td>
                    <td className="px-4 py-3">
                      <GroupSelect
                        value={a.group_id || null}
                        groups={wbGroups}
                        onChange={(gid) => {
                          void api.workbuddy.accountMove(a.id, gid).then(() => {
                            // 本地同步账号分组 + 重取分组计数（不整表刷新）
                            setAccounts((prev) =>
                              prev.map((x) => (x.id === a.id ? { ...x, group_id: gid ?? '' } : x)),
                            );
                            reloadGroups();
                            // 审查修复（L38）：行内分组调整成功补可见反馈（原先仅失败有提示）
                            pushToast('success', `「${a.nickname || a.id}」分组已调整`);
                          }).catch((err) => pushToast('error', `分组调整失败：${String(err)}`));
                        }}
                      />
                    </td>
                    <td className="px-4 py-3">
                      <TagChips
                        tagIds={tagMap[a.id] ?? a.tags}
                        allTags={tagDefs}
                        onEdit={() => setTagEditTarget(a)}
                      />
                    </td>
                    <td className="px-4 py-3">
                      {a.edition_type ? (
                        <Badge
                          tone={a.edition_type.toLowerCase() === 'pro' ? 'blue' : a.is_current ? 'violet' : 'slate'}
                          title={a.is_current ? `当前套餐：${a.edition_type}` : a.edition_type}
                        >
                          {a.edition_type}
                        </Badge>
                      ) : (
                        <span className="text-xs text-slate-300 dark:text-zinc-600">—</span>
                      )}
                    </td>
                    <td className="px-4 py-3">
                      {pkgs.length > 0 ? (
                        <div className="flex flex-col items-start gap-1">
                          <button
                            className="flex items-center gap-1 text-xs text-brand-600 hover:underline dark:text-brand-400"
                            onClick={() => setDetailFor(a)}
                          >
                            <Coins size={13} /> {pkgs.length} 个包
                          </button>
                          {soonestExpire != null && (
                            <Badge
                              tone="amber"
                              title={`有积分包将于 ${new Date(soonestExpire * 1000).toLocaleDateString('zh-CN')} 过期，明细见积分包弹窗`}
                            >
                              7 日内到期
                            </Badge>
                          )}
                        </div>
                      ) : (
                        <span className="text-xs text-slate-300">-</span>
                      )}
                    </td>
                    <td className="px-4 py-3 text-right tabular-nums">
                      {a.credits_balance != null ? a.credits_balance.toFixed(2) : '-'}
                    </td>
                    <td className="px-4 py-3 text-xs">
                      <div className={tokenTone(a.access_token_expires_at)}>{fmtExpire(a.access_token_expires_at)}</div>
                      {a.refresh_token_expires_at && (
                        <div className="text-slate-400">RT {fmtExpire(a.refresh_token_expires_at)}</div>
                      )}
                    </td>
                    <td className="px-4 py-3">
                      {(() => {
                        const rec = checkinMap.get(a.id);
                        if (!rec) return <Badge tone="slate">未签</Badge>;
                        if (rec.status === 'fail') return <Badge tone="red">签到失败</Badge>;
                        if (rec.status === 'already') return <Badge tone="blue">已签（本轮已签）</Badge>;
                        return <Badge tone="green">已签{rec.reward != null ? ` +${rec.reward}` : ''}</Badge>;
                      })()}
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex flex-col gap-1">
                        <div className="flex items-center gap-1">
                          {(() => {
                            // 网关池禁用归因联表（issue #278 P0-2）：运行期禁用不回写 DB，
                            // 仅凭 needs_relogin 的「备用」徽标对 401 会话失效完全失明——
                            // diagnose 命中禁用时覆盖展示归因与自助指引（docker 镜像：
                            // sync_disabled=运行态可恢复 / disabled=落库需重登）
                            const diag = a.id ? poolDiag.get(a.id) : undefined;
                            if (diag?.disabled) {
                              return (
                                <Badge tone="red" title="登录态失效（落库同步侧禁用）：needs_relogin 装配，请重新登录账号恢复">
                                  登录失效
                                </Badge>
                              );
                            }
                            if (diag?.sync_disabled) {
                              if (diag.reason.includes('Forbidden')) {
                                return (
                                  <Badge tone="amber" title="上游限制（网关运行期禁用）：账号被上游风控限制，重新登录无效；等待限制解除或申诉。可通过「重新启用」探测恢复">
                                    上游限制
                                  </Badge>
                                );
                              }
                              if (diag.reason.includes('refresh_token_invalid')) {
                                return (
                                  <Badge tone="red" title="凭证失效（网关运行期禁用）：refresh_token 已判定失效，请重新登录账号恢复">
                                    凭证失效
                                  </Badge>
                                );
                              }
                              return (
                                <Badge tone="red" title="会话失效（网关运行期禁用）：上游返回 401 会话失效，可通过「重新启用」探测恢复">
                                  会话失效
                                </Badge>
                              );
                            }
                            if (a.is_current) return <Badge tone="green">在线</Badge>;
                            if (a.needs_relogin) return <Badge tone="red">需重登</Badge>;
                            return <Badge tone="slate">备用</Badge>;
                          })()}
                          {a.is_current_workbuddy && (
                            <Badge tone="green" title="WorkBuddy 端当前账号（切换桥标记，与 CodeBuddy 端相互独立）">
                              WB当前
                            </Badge>
                          )}
                          {a.is_current_codebuddy && (
                            <Badge tone="violet" title="CodeBuddy 端当前登录账号（客户端 genie.userId 实测，与 WorkBuddy 端相互独立）">
                              CB当前
                            </Badge>
                          )}
                        </div>
                      </div>
                    </td>
                    <td className="px-4 py-3">
                      <div className="flex justify-end gap-1">
                        <button
                          title={rowOpKind === 'refresh' ? '凭证续期中…' : '凭证续期（refreshToken 换新 accessToken）'}
                          onClick={() => void handleRefreshToken(a)}
                          disabled={rowOpKind != null || !a.has_credential}
                          className={`btn-ghost !p-2 text-amber-500 hover:bg-amber-50 dark:hover:bg-amber-500/10 ${rowOpKind != null ? 'opacity-40 cursor-not-allowed' : ''}`}
                        >
                          {rowOpKind === 'refresh' ? <Loader2 size={14} className="animate-spin" /> : <KeyRound size={14} />}
                        </button>
                        {/* 网关运行期禁用「重新启用」（issue #278 P1-3，docker 镜像口径）：
                            仅对运行态热禁用（sync_disabled）且未落库禁用显示——落库同步
                            侧禁用（disabled=true，needs_relogin）必须走重登链路，强行
                            启用只会拿旧凭证继续 401。流程：先刷新凭证探测（成功=上游
                            认新 token）→ 复位网关内存禁用态恢复调度 */}
                        {(() => {
                          const diag = a.id ? poolDiag.get(a.id) : undefined;
                          if (!diag?.sync_disabled || diag.disabled) return null;
                          const reenabling = rowOpKind === 'reenable';
                          return (
                            <button
                              title={`重新启用：先刷新凭证探测上游（失败则说明凭证已失效，请重登）；成功后清除网关禁用恢复调度${diag.reason ? `\n禁用归因：${diag.reason}` : ''}`}
                              onClick={() => void handleReenable(a)}
                              disabled={rowOpKind != null}
                              className={`btn-ghost !p-2 text-amber-600 hover:bg-amber-50 dark:text-amber-400 dark:hover:bg-amber-950/40 ${rowOpKind != null ? 'opacity-40 cursor-not-allowed' : ''}`}
                            >
                              {reenabling ? <Loader2 size={14} className="animate-spin" /> : <ArchiveRestore size={14} />}
                            </button>
                          );
                        })()}
                        <button title="编辑账号" onClick={() => handleEdit(a)} className="btn-ghost !p-2">
                          <Pencil size={14} />
                        </button>
                        <button
                          title="删除账号"
                          onClick={() => handleDelete(a)}
                          className="btn-ghost !p-2 text-rose-500 hover:bg-rose-50 dark:hover:bg-rose-500/10"
                        >
                          <Trash2 size={14} />
                        </button>
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {/* 导入预览确认弹框 */}
      <Modal
        open={scanPreview != null}
        onClose={() => {
          if (!confirmImportBusy) setScanPreview(null);
        }}
        title="扫描本机账号"
        footer={
          <>
            <button className="btn-outline" onClick={() => setScanPreview(null)} disabled={confirmImportBusy}>取消</button>
            <button className="btn-primary" onClick={() => void confirmImport()} disabled={confirmImportBusy}>
              {confirmImportBusy ? <Spinner /> : null} 确认入池
            </button>
          </>
        }
      >
        <div className="space-y-1 text-sm">
          <div className="flex items-center gap-2">
            <span>检测到本机登录账号，确认导入账号池？</span>
            {scanPreview?.already_in_pool === true && (
              <Badge tone="amber">已在池中（保存将更新凭证）</Badge>
            )}
          </div>
          <div className="rounded-lg bg-slate-50 p-3 text-xs dark:bg-zinc-900">
            <div>昵称：{scanPreview?.nickname || '(未识别)'}</div>
            <div className="font-mono">uid：{scanPreview?.uid || '(未识别)'}</div>
            <div className="mt-1 text-slate-400">凭证将仅存本地（等同密码，全程掩码展示）</div>
          </div>
        </div>
      </Modal>

      {/* 删除确认弹框（禁 window.confirm，红线） */}
      <Modal
        open={deleteFor != null}
        onClose={() => {
          if (!deleteBusy) setDeleteFor(null);
        }}
        title="删除账号"
        footer={
          <>
            <button className="btn-outline" onClick={() => setDeleteFor(null)} disabled={deleteBusy}>取消</button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              onClick={() => void confirmDelete()}
              disabled={deleteBusy}
            >
              {deleteBusy ? <Spinner /> : null} 确认删除
            </button>
          </>
        }
      >
        <div className="text-sm">
          确定删除账号「{deleteFor?.nickname || deleteFor?.id}」？
          <div className="mt-1 text-xs text-slate-400">仅移出账号池，不影响凭证文件。</div>
        </div>
      </Modal>

      <BatchDeleteConfirmModal
        open={batchDeleteOpen}
        names={selectedAccounts.map((a) => a.nickname || a.id)}
        busy={batchBusy}
        onClose={() => {
          if (!batchBusy) setBatchDeleteOpen(false);
        }}
        onConfirm={() => void confirmBatchDelete()}
      />

      {/* 含凭证导出二次确认弹框（审查 P0-2；禁 window.confirm，红线） */}
      <Modal
        open={credExportConfirm}
        onClose={() => {
          if (!exportBusy) setCredExportConfirm(false);
        }}
        title="确认导出明文凭证"
        footer={
          <>
            <button className="btn-outline" disabled={exportBusy} onClick={() => setCredExportConfirm(false)}>
              取消
            </button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              disabled={exportBusy}
              onClick={() => void doExport()}
            >
              {exportBusy ? <Spinner /> : null} 我已知晓风险，继续导出
            </button>
          </>
        }
      >
        <div className="space-y-3 text-sm">
          <div>即将导出 {accounts.length} 个账号，文件固定包含明文凭证（refreshToken / accessToken）。</div>
          <div className="flex items-start gap-2 rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-300">
            <ShieldAlert size={14} className="mt-0.5 shrink-0" />
            <span>
              导出文件等同密码。仅应在可信环境用于账号迁移，导出后请妥善保管，切勿通过不可信渠道传输。
            </span>
          </div>
        </div>
      </Modal>

      {/* 编辑弹框（禁 window.prompt，红线） */}
      <Modal
        open={editFor != null}
        onClose={() => {
          if (!editBusy) setEditFor(null);
        }}
        title="编辑账号"
        footer={
          <>
            <button className="btn-outline" onClick={() => setEditFor(null)} disabled={editBusy}>取消</button>
            <button className="btn-primary" onClick={() => void confirmEdit()} disabled={editBusy}>
              {editBusy ? <Spinner /> : null} 保存
            </button>
          </>
        }
      >
        <label className="block text-sm">
          <span className="mb-1 block text-xs font-medium text-slate-500">显示名</span>
          <input
            className="input w-full"
            value={editName}
            onChange={(e) => setEditName(e.target.value)}
            placeholder="账号显示名"
          />
        </label>
        <label className="mt-3 block text-sm">
          <span className="mb-1 block text-xs font-medium text-slate-500">
            独立出口代理（P4 防风控，留空 = 直连）
          </span>
          <input
            className="input w-full"
            value={editProxyUrl}
            onChange={(e) => setEditProxyUrl(e.target.value)}
            placeholder="http://127.0.0.1:7890"
          />
          <span className="mt-1 block text-xs text-slate-400">
            该账号签到/成长请求经此代理出网，与其他账号出口隔离；需以 http:// 或 https:// 开头
          </span>
        </label>
      </Modal>

      {/* OAuth 扫码弹框（F-50：后端全流程，事件驱动进度展示） */}
      <Modal
        open={oauthOpen}
        onClose={() => setOauthOpen(false)}
        title="OAuth 登录"
      >
        <div className="space-y-3 text-sm">
          <div className="flex items-center gap-2">
            {oauthStage === 'success' ? (
              <Badge tone="green">完成</Badge>
            ) : oauthStage === 'error' ? (
              <Badge tone="red">失败</Badge>
            ) : (
              <>
                <Spinner />
                <span className="text-xs text-slate-400">流程进行中（最长 300 秒）</span>
              </>
            )}
          </div>
          <div className="rounded-lg bg-slate-50 p-3 text-xs dark:bg-zinc-900">{oauthMessage || '等待开始…'}</div>
          {oauthStage !== 'success' &&
            (oauthAuthUrl ? (
              <div className="space-y-1.5 text-xs text-slate-400">
                <div>点击链接在新标签页完成登录；也可复制链接到其他设备浏览器打开：</div>
                <div className="flex items-start gap-2">
                  <a
                    href={oauthAuthUrl}
                    target="_blank"
                    rel="noreferrer"
                    className="min-w-0 flex-1 font-mono break-all text-indigo-500 underline dark:text-indigo-400"
                    title="打开登录页"
                  >
                    {oauthAuthUrl}
                  </a>
                  <button
                    className="btn-outline shrink-0 !px-2 !py-1 !text-xs"
                    onClick={() => void copyOauthUrl()}
                    title="复制完整登录链接"
                  >
                    <Copy size={12} /> 复制完整链接
                  </button>
                </div>
                <div>若页面提示登录链接不完整，请复制完整链接到新标签页打开。</div>
              </div>
            ) : (
              <div className="text-xs text-slate-400">未获取到登录链接，请查看应用日志</div>
            ))}
          <div className="text-xs text-slate-400">
            登录成功后账号自动入池，凭证仅写入本地 token store（全程掩码，不上传）。
          </div>
        </div>
      </Modal>

      {/* 积分包明细弹窗（F-56） */}
      <Modal
        open={detailFor != null}
        onClose={() => setDetailFor(null)}
        size="lg"
        bodyClass="max-h-[70vh] overflow-y-auto"
        title={`${detailFor?.nickname || detailFor?.id || ''} · 共 ${credits.get(detailFor?.id ?? '')?.length ?? 0} 个积分包`}
      >
        {(credits.get(detailFor?.id ?? '') ?? []).length === 0 ? (
          <p className="py-6 text-center text-xs text-slate-400">
            暂无积分包明细：请先在「积分看板」页查询（需账号已录入凭证）
          </p>
        ) : (
          <div className="space-y-3">
            {(credits.get(detailFor?.id ?? '') ?? []).map((p, i) => (
              <div key={i} className="rounded-lg border border-slate-100 p-3 dark:border-zinc-800">
                <div className="flex items-center justify-between gap-2">
                  <span className="truncate text-sm font-medium">{p.name}</span>
                  <span className="shrink-0 tabular-nums text-sm">
                    {(p.remaining ?? 0).toFixed(2)} / {(p.total ?? 0).toFixed(2)}
                    <span className="ml-2 text-xs text-slate-400">已用 {(p.used ?? 0).toFixed(2)}</span>
                  </span>
                </div>
                <div className="mt-1.5 flex items-center gap-2">
                  <span className={p.expire_soon ? 'text-xs text-rose-500' : 'text-xs text-slate-400'}>
                    {p.end_time ? `到期 ${p.end_time.slice(0, 10).replace(/-/g, '/')}` : '到期时间未知'}
                  </span>
                  {p.expire_soon && <Badge tone="red">即将到期</Badge>}
                </div>
                <div className="mt-2 h-2 w-full overflow-hidden rounded-full bg-slate-200 dark:bg-zinc-800">
                  <div
                    className="h-full rounded-full bg-emerald-500"
                    style={{ width: `${p.total > 0 ? Math.min(100, Math.round((p.remaining / p.total) * 100)) : 0}%` }}
                  />
                </div>
              </div>
            ))}
          </div>
        )}
      </Modal>

      {/* 分组管理弹框（复用 Trae GroupsModal，WB 分组走 workbuddy_groups_* 命令）。
          写操作反馈对齐 Trae 侧（审查 F1.1）：成功 toast + 失败 catch 提示，
          不再静默 reject（此前失败无任何提示且产生 unhandled rejection） */}
      <GroupsModal
        open={groupOpen}
        onClose={() => setGroupOpen(false)}
        groups={wbGroups}
        poolBadges={poolBadges}
        onCreate={async (name, color) => {
          try {
            await api.workbuddy.groups.create(name, color);
            reloadGroups();
            pushToast('success', `分组「${name}」已创建`);
          } catch (err) {
            pushToast('error', `创建分组失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.workbuddy.groups.update(id, { name });
            reloadGroups();
            pushToast('success', '分组已重命名');
          } catch (err) {
            pushToast('error', `重命名失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.workbuddy.groups.update(id, { color });
            reloadGroups();
          } catch (err) {
            pushToast('error', `改色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.workbuddy.groups.remove(id);
            reloadGroups();
            await refresh(); // 组内账号回落「未分组」，列表同步
            pushToast('info', '分组已删除');
          } catch (err) {
            pushToast('error', `删除分组失败：${String(err)}`);
            throw err;
          }
        }}
      />

      {/* 共享标签管理 + 账号标签编辑（三池通用，P1 需求③） */}
      <TagsModal
        open={tagsOpen}
        onClose={() => setTagsOpen(false)}
        tags={tagDefs}
        onCreate={async (name, color) => {
          try {
            await api.tags.create(name, color);
            reloadTags();
          } catch (err) {
            pushToast('error', `创建标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.tags.update(id, { name });
            pushToast('success', `标签已重命名为「${name}」`);
            reloadTags();
          } catch (err) {
            pushToast('error', `重命名标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.tags.update(id, { color });
            pushToast('success', '标签颜色已更新');
            reloadTags();
          } catch (err) {
            pushToast('error', `修改标签颜色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.tags.remove(id);
            reloadTags();
            await refresh(); // 绑定清理后列表同步
            pushToast('success', '标签已删除，引用已清理');
          } catch (err) {
            pushToast('error', `删除标签失败：${String(err)}`);
            throw err;
          }
        }}
      />
      <AccountTagsEditModal
        open={tagEditTarget != null}
        onClose={() => setTagEditTarget(null)}
        accountName={tagEditTarget?.nickname || tagEditTarget?.id || ''}
        tags={tagDefs}
        selected={tagEditTarget ? (tagMap[tagEditTarget.id] ?? tagEditTarget.tags ?? []) : []}
        onSave={async (ids) => {
          if (!tagEditTarget) return;
          await saveAccountTags(tagEditTarget.id, ids);
        }}
      />

      {/* 使用帮助弹框（与 Trae 账号管理同款入口样式，内容为 Buddy 特性口径） */}
      <BuddyHelpModal open={helpOpen} onClose={() => setHelpOpen(false)} />
    </div>
  );
}