import { useEffect, useRef, useState } from 'react';
import { Eye, EyeOff, Trash2 } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import { Badge, Modal, Spinner } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { withMinDelay } from '../../lib/delay';
import type { DuMateAccountView, GroupView } from '../../types';

/** DuMate 账号管理：明文 Cookie 只做一次提交，回显只有掩码。 */
export default function DuMateAccounts() {
  const toast = useAppStore((s) => s.pushToast);
  const [accounts, setAccounts] = useState<DuMateAccountView[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [cookie, setCookie] = useState('');
  const [name, setName] = useState('');
  const [groupId, setGroupId] = useState('');
  const [groups, setGroups] = useState<GroupView[]>([]);
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState('');
  const [showCookie, setShowCookie] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<DuMateAccountView | null>(null);
  const [deleting, setDeleting] = useState(false);
  const cookieRef = useRef<HTMLInputElement>(null);

  const load = async () => {
    setLoading(true);
    try {
      setAccounts(await api.dumate.accountsList());
      setLoadError('');
    } catch (e) {
      setLoadError(String(e));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
    api.groups.list().then(setGroups).catch(() => setGroups([]));
  }, []);

  const importAccount = async (e: React.FormEvent) => {
    e.preventDefault();
    const value = cookie.trim();
    setFormError('');
    if (!value.includes('BDUSS=')) {
      setFormError('Cookie 必须包含 BDUSS，且只能粘贴单行 Cookie。');
      cookieRef.current?.focus();
      return;
    }
    setSubmitting(true);
    try {
      await withMinDelay(
        api.dumate.importCookie(value, name.trim() || undefined, groupId || undefined),
        500,
      );
      setCookie('');
      setName('');
      setGroupId('');
      setShowCookie(false);
      toast('success', 'DuMate 账号已写入本地凭证库');
      await load();
    } catch (err) {
      setFormError(String(err));
      toast('error', 'DuMate 账号保存失败：' + String(err).slice(0, 120));
    } finally {
      setSubmitting(false);
    }
  };

  const confirmDelete = async () => {
    if (!deleteTarget) return;
    setDeleting(true);
    try {
      await withMinDelay(api.dumate.accountDelete(deleteTarget.id), 400);
      setDeleteTarget(null);
      toast('success', 'DuMate 账号已删除');
      await load();
    } catch (e) {
      toast('error', '删除失败：' + String(e).slice(0, 120));
    } finally {
      setDeleting(false);
    }
  };

  return (
    <div className="space-y-4">
      <PageHeader title="DuMate 账号管理" desc="网页 Cookie 手工入池；明文只提交一次，列表只显示掩码与凭证状态。" />
      <form onSubmit={importAccount} className="card space-y-3 p-4" aria-labelledby="dumate-form-title">
        <h2 id="dumate-form-title" className="text-sm font-medium">添加 / 更新账号</h2>
        <div>
          <label htmlFor="dumate-cookie" className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">
            Cookie（必填，包含 BDUSS，单行）
          </label>
          <div className="flex gap-1">
            <input
              id="dumate-cookie"
              ref={cookieRef}
              type={showCookie ? 'text' : 'password'}
              value={cookie}
              onChange={(e) => setCookie(e.target.value)}
              required
              autoComplete="new-password"
              spellCheck={false}
              aria-invalid={formError ? true : undefined}
              aria-describedby={formError ? 'dumate-form-error' : 'dumate-cookie-help'}
              className="input w-full font-mono text-xs"
              placeholder="BDUSS=...; STOKEN=..."
            />
            <button
              type="button"
              className="btn-outline shrink-0 !px-2"
              aria-label={showCookie ? '隐藏 Cookie' : '显示 Cookie'}
              aria-pressed={showCookie}
              onClick={() => setShowCookie((v) => !v)}
            >
              {showCookie ? <EyeOff size={14} /> : <Eye size={14} />}
            </button>
          </div>
          <p id="dumate-cookie-help" className="mt-1 text-[11px] text-slate-400">仅在本机提交时使用；保存成功后立即清空，列表永不回显完整 Cookie。</p>
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <label className="block">
            <span className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">显示名（可选）</span>
            <input className="input w-full" value={name} onChange={(e) => setName(e.target.value)} maxLength={60} />
          </label>
          <label className="block">
            <span className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">分组（可选）</span>
            <select className="input w-full" value={groupId} onChange={(e) => setGroupId(e.target.value)}>
              <option value="">未分组</option>
              {groups.map((g) => <option key={g.id} value={g.id}>{g.name}</option>)}
            </select>
          </label>
        </div>
        {formError && <p id="dumate-form-error" role="alert" className="text-xs text-rose-600 dark:text-rose-400">错误：{formError}</p>}
        <div className="flex flex-wrap gap-2">
          <button type="submit" className="btn-primary" disabled={submitting}>
            {submitting ? <span className="inline-flex items-center gap-1"><Spinner className="h-3.5 w-3.5" /> 校验并保存…</span> : '校验并保存'}
          </button>
          <button type="button" className="btn-outline" disabled={!cookie || submitting} onClick={() => void api.dumate.validateCookie(cookie).then(() => toast('success', 'Cookie 通过上游校验')).catch((e) => toast('error', '校验失败：' + String(e).slice(0, 120)))}>
            仅校验
          </button>
        </div>
        <p className="text-[11px] text-slate-400">同一 BDUSS 再次录入会更新原账号；校验不通过时不会保存。错误文案已脱敏，不会回显 Cookie。</p>
      </form>

      <div className="card p-4">
        <h2 className="mb-2 text-sm font-medium">已保存账号</h2>
        {loading ? (
          <p className="flex items-center gap-2 text-xs text-slate-400"><Spinner className="h-3.5 w-3.5" /> 加载中…</p>
        ) : loadError ? (
          <div role="alert" className="text-xs text-rose-600 dark:text-rose-400">
            账号列表加载失败：{loadError}
            <button type="button" className="btn-outline ml-3 !px-2 !py-1" onClick={() => void load()}>重试</button>
          </div>
        ) : accounts.length === 0 ? (
          <p className="text-xs text-slate-400">暂无 DuMate 账号，先在上方粘贴 Cookie 并校验保存。</p>
        ) : (
          <ul className="divide-y divide-slate-100 dark:divide-zinc-800">
            {accounts.map((a) => (
              <li key={a.id} className="flex flex-wrap items-center gap-2 py-2 text-xs">
                <span className="font-medium text-slate-700 dark:text-zinc-200">{a.name}</span>
                <code className="text-slate-400">{a.cookie_masked}</code>
                <Badge tone={a.has_credential ? 'green' : 'red'}>{a.has_credential ? '凭证已保存' : '凭证缺失'}</Badge>
                <Badge tone={a.enabled ? 'green' : 'slate'}>{a.enabled ? '启用' : '停用'}</Badge>
                <span className="text-slate-400">{a.group_id || '未分组'}</span>
                <button
                  type="button"
                  className="btn-ghost !p-1.5 ml-auto"
                  title={a.enabled ? '停用账号' : '启用账号'}
                  disabled={submitting}
                  onClick={() => void api.dumate.accountUpdate(a.id, { enabled: !a.enabled }).then(() => void load()).catch((e) => toast('error', '更新失败：' + String(e).slice(0, 120)))}
                >
                  {a.enabled ? '停用' : '启用'}
                </button>
                <button type="button" className="btn-ghost !p-1.5" title="删除账号与本地凭证" onClick={() => setDeleteTarget(a)}>
                  <Trash2 size={14} className="text-rose-500" />
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>

      <Modal
        open={deleteTarget != null}
        onClose={() => setDeleteTarget(null)}
        title="删除 DuMate 账号"
        footer={<><button type="button" className="btn-outline" onClick={() => setDeleteTarget(null)}>取消</button><button type="button" className="btn-primary" disabled={deleting} onClick={() => void confirmDelete()}>{deleting ? '删除中…' : '确认删除'}</button></>}
      >
        <p className="text-sm">确认删除「{deleteTarget?.name ?? ''}」及其本地 Cookie？删除后无法恢复。</p>
      </Modal>
    </div>
  );
}
