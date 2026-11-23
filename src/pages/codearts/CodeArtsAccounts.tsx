import { useCallback, useEffect, useState } from 'react';
import {
  AlertTriangle,
  Download,
  HelpCircle,
  KeyRound,
  Loader2,
  Pencil,
  PlayCircle,
  RefreshCw,
  ShieldAlert,
  Tags,
  Trash2,
  Upload,
  UserPlus,
  Users,
} from 'lucide-react';
import { open, save } from '@tauri-apps/plugin-dialog';
import PageHeader from '../../components/PageHeader';
import { Badge, EmptyState, Modal } from '../../components/ui';
import { api } from '../../lib/tauri';
import { GroupSelect } from '../accounts/GroupSelect';
import { GroupsModal, computePoolBadges } from '../accounts/GroupsModal';
import { useAppStore } from '../../store';
import type { CodeartsAccountView, CodeartsImportPreview, GroupView } from '../../types';
import { listen } from '@tauri-apps/api/event';

/**
 * codearts-accounts 账号管理：账号列表 + AK/SK 手工录入 + 华为云 OAuth 登录
 * （PKCE+DPoP，系统浏览器授权不抢占窗口）+ 改名/备注/分组 + 单账号重试签到
 * + 帮助 / 导出账号（含明文凭据，强确认）/ 导入账号（预览勾选）/ 分组管理。
 */
type ConfirmTarget = { kind: 'remove'; account: CodeartsAccountView } | null;

export default function CodeArtsAccounts() {
  const pushToast = useAppStore((s) => s.pushToast);
  const startCodeartsCheckin = useAppStore((s) => s.startCodeartsCheckin);
  const checkinRunning = useAppStore((s) => s.codeartsCheckin.running);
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
  // 华为云 OAuth 登录（进度弹框 + 手动访问授权页兜底）
  const [oauthRunning, setOauthRunning] = useState(false);
  const [oauthMsg, setOauthMsg] = useState('');
  const [oauthUrl, setOauthUrl] = useState('');
  // 编辑弹框（改名/备注/分组）
  const [editing, setEditing] = useState<CodeartsAccountView | null>(null);
  const [editName, setEditName] = useState('');
  const [editNote, setEditNote] = useState('');
  const [editGroup, setEditGroup] = useState<string | null>(null);
  const [editBusy, setEditBusy] = useState(false);
  // 破坏性操作确认（禁 window.confirm）
  const [confirmTarget, setConfirmTarget] = useState<ConfirmTarget>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);
  const [retryingId, setRetryingId] = useState<string | null>(null);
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

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const [accs, gs] = await Promise.all([
        api.codearts.accountsList(),
        api.groups.sharedList().catch(() => [] as GroupView[]),
      ]);
      setAccounts(accs);
      setGroups(gs);
    } catch (err) {
      pushToast('error', `读取账号失败：${String(err)}`);
    } finally {
      setLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // OAuth 进度/终态事件（系统浏览器授权，回调经本地回环写回凭据）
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
        },
      ),
      listen<{ ok: boolean; id: string; name: string; message: string }>(
        'codearts-oauth-done',
        (e) => {
          if (disposed) return;
          const p = e.payload;
          setOauthRunning(false);
          if (p.ok) {
            pushToast('success', `CodeArts 登录成功：${p.name || p.id}`);
            void refresh();
          } else {
            pushToast('error', `CodeArts 登录失败：${p.message}`);
          }
        },
      ),
    ]).then(([a, b]) => {
      if (disposed) { a(); b(); return; }
      unprog = a; undone = b;
    });
    // 5 分钟看门狗：回填卡住时解除运行态
    const timer = window.setTimeout(() => setOauthRunning(false), 300_000);
    return () => {
      disposed = true;
      window.clearTimeout(timer);
      unprog?.(); undone?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const startOAuth = async () => {
    setOauthRunning(true);
    setOauthMsg('正在启动华为云授权…');
    setOauthUrl('');
    try {
      const url = await api.codearts.oauthLogin();
      setOauthUrl(url);
    } catch (err) {
      setOauthRunning(false);
      pushToast('error', `启动 OAuth 失败：${String(err)}`);
    }
  };

  const cancelOAuth = async () => {
    try { await api.codearts.oauthCancel(); } catch { /* 忽略 */ }
    setOauthRunning(false);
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

  // 单账号重试签到：仅对该账号发起一轮，跳过今日已签
  const retryCheckin = async (a: CodeartsAccountView) => {
    if (checkinRunning || retryingId) return;
    setRetryingId(a.id);
    try {
      await startCodeartsCheckin({ user_ids: [a.id], skip_checked_in: true });
      pushToast('info', `已发起「${a.name || a.id}」签到重试，结果请以签到页进度为准`);
    } catch (err) {
      pushToast('error', `发起签到重试失败：${String(err)}`);
    } finally {
      setRetryingId(null);
    }
  };

  // ── 导出 / 导入 ──────────────────────────────────────────────────────────

  const exportAccounts = () => {
    if (accounts.length === 0) {
      pushToast('warn', '没有账号可导出');
      return;
    }
    // 导出文件恒含明文 AK/SK，先强确认（禁 window.confirm）
    setExportConfirming(true);
  };

  const doExportAccounts = async () => {
    setExportConfirming(false);
    setExporting(true);
    try {
      const payload = await api.codearts.accountsExport();
      const content = JSON.stringify(payload, null, 2);
      const fileStamp = new Date().toISOString().slice(0, 19).replace(/[T:]/g, '-');
      const filePath = await save({
        defaultPath: `codearts-accounts-${fileStamp}.json`,
        filters: [{ name: 'JSON', extensions: ['json'] }],
      });
      if (!filePath) return;
      await api.misc.writeTextFile(filePath, content);
      pushToast('success', `已导出 ${accounts.length} 个账号到 ${filePath}`);
    } catch (err) {
      pushToast('error', `导出失败：${String(err)}`);
    } finally {
      setExporting(false);
    }
  };

  const importAccounts = async () => {
    if (fileImporting) return;
    setFileImporting(true);
    try {
      const filePath = await open({
        multiple: false,
        filters: [{ name: 'JSON', extensions: ['json'] }],
      });
      if (!filePath || typeof filePath !== 'string') return;
      const content = await api.misc.readTextFile(filePath);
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

  // 按分组筛选后的账号（'all' / 'ungrouped' / 具体 group_id）
  const filtered = accounts.filter((a) =>
    filter === 'all' ? true : filter === 'ungrouped' ? !a.group_id : a.group_id === filter,
  );

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="CodeArts · 账号管理"
        desc="华为云 OAuth 登录 / AK/SK 手工录入 · 改名/备注/分组 · 单账号签到重试"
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
            <button className="btn-primary" onClick={() => setShowImport(true)}>
              <UserPlus size={15} /> 录入 AK/SK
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
              onClick={() => setFilter('all')}
              className={`chip border ${filter === 'all' ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
            >
              全部 ({accounts.length})
            </button>
            <button
              onClick={() => setFilter('ungrouped')}
              className={`chip border ${filter === 'ungrouped' ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
            >
              未分组 ({accounts.filter((a) => !a.group_id).length})
            </button>
            {groups.map((g) => (
              <button
                key={g.id}
                onClick={() => setFilter(g.id)}
                className={`chip border ${filter === g.id ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
                style={{ borderColor: filter === g.id ? g.color : undefined }}
              >
                <span className="inline-block h-2 w-2 rounded-full" style={{ background: g.color }} />
                {g.name} ({accounts.filter((a) => a.group_id === g.id).length})
              </button>
            ))}
          </div>

          <div className="card overflow-x-auto">
            {filtered.length === 0 ? (
              <div className="p-6">
                <EmptyState
                  icon={<Users size={26} />}
                  title={filter === 'all' ? '暂无 CodeArts 账号' : '此分组下没有账号'}
                  hint="可通过右上角「OAuth 登录」「录入 AK/SK」添加，或调整分组筛选。"
                />
              </div>
            ) : (
          <table className="w-full min-w-[760px] text-sm">
            <thead className="bg-slate-50 text-xs uppercase text-slate-500 dark:bg-zinc-900">
              <tr>
                <th className="px-4 py-2 text-left">账号</th>
                <th className="px-4 py-2 text-left">AK</th>
                <th className="px-4 py-2 text-left">分组</th>
                <th className="px-4 py-2 text-left">凭证</th>
                <th className="px-4 py-2 text-right">积分余额</th>
                <th className="px-4 py-2 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              {filtered.map((a) => (
                <tr key={a.id} className="row-hover border-t border-slate-200 dark:border-zinc-800">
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
                    <div className="flex flex-col gap-1">
                      <Badge tone={a.has_credential ? 'green' : 'red'}>
                        {a.has_credential ? '已录入' : '无凭证'}
                      </Badge>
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
                  <td className="px-4 py-3 text-right tabular-nums text-xs">
                    {a.credits_balance != null ? a.credits_balance.toLocaleString() : '-'}
                  </td>
                  <td className="px-4 py-3 text-right">
                    <div className="flex justify-end gap-1">
                      <button
                        className="btn-ghost !px-2 !py-1 text-xs"
                        title="改名/备注"
                        onClick={() => openEdit(a)}
                      >
                        <Pencil size={14} /> 编辑
                      </button>
                      <button
                        className="btn-ghost !px-2 !py-1 text-xs"
                        title="对该账号重试签到"
                        disabled={checkinRunning || retryingId === a.id}
                        onClick={() => void retryCheckin(a)}
                      >
                        {retryingId === a.id ? (
                          <Loader2 size={14} className="animate-spin" />
                        ) : (
                          <PlayCircle size={14} />
                        )}{' '}
                        重试签到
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
            即将导出 {accounts.length} 个账号，文件包含明文 AK/SK 与 OAuth 续期材料（等同密码）。
          </div>
          <div className="flex items-start gap-2 rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-300">
            <ShieldAlert size={14} className="mt-0.5 shrink-0" />
            <span>仅应在可信环境用于账号迁移，导出后请妥善保管，切勿通过不可信渠道传输。</span>
          </div>
        </div>
      </Modal>

      {/* 导入预览（勾选后按索引导入） */}
      <Modal
        open={!!importPreviewData}
        onClose={() => setImportPreviewData(null)}
        title="导入预览"
        size="lg"
        footer={
          <>
            <button onClick={() => setImportPreviewData(null)} className="btn-ghost">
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
              <PlayCircle size={15} className="text-amber-500" /> 签到与重试
            </h3>
            <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
              页面提供单账号「重试签到」，仅对该账号发起一轮且跳过今日已签，适合个别账号失败后补签；
              批量签到请到「CodeArts · 签到」页执行。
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

      {/* 华为云 OAuth 授权进度（系统浏览器已打开，本弹框只展示状态，不抢占焦点） */}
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
              已用系统默认浏览器打开华为云授权页。完成登录后凭据会自动写回，无需手动复制。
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
    </div>
  );
}
