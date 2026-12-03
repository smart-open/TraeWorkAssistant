import { useEffect, useMemo, useState } from 'react';
import PageHeader from '../../components/PageHeader';
import { Badge, Spinner } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import type { ApiPoolFile, DuMateAccountView, UnifiedModel } from '../../types';

/** DuMate 资源目录与入池状态：只有证据模型，倍率未知显示「—」。 */
export default function DuMateApiService() {
  const toast = useAppStore((s) => s.pushToast);
  const [models, setModels] = useState<UnifiedModel[]>([]);
  const [accounts, setAccounts] = useState<DuMateAccountView[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [toggling, setToggling] = useState<string | null>(null);
  const [poolFile, setPoolFile] = useState<ApiPoolFile | null>(null);
  const [enabled, setEnabled] = useState(false);
  const [saving, setSaving] = useState(false);

  const load = async () => {
    setLoading(true);
    try {
      const [list, accts, pool] = await Promise.all([
        api.apiServer.unifiedModels(),
        api.dumate.accountsList(),
        api.apiServer.poolList(),
      ]);
      setModels(list.filter((m) => m.sources.some((s) => s.pool === 'dumate')));
      setAccounts(accts);
      setPoolFile(pool);
      setEnabled(pool.dumate_enabled ?? false);
      setError('');
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  };

  // 本池上游开关：保存后运行中网关即时热生效（关闭不删账号配置，仅停止调度）
  const saveSwitch = async () => {
    if (!poolFile) {
      toast('error', '池配置未加载，无法保存（请先刷新重试）');
      return;
    }
    setSaving(true);
    try {
      await api.apiServer.poolSet(poolFile.enabled_uids ?? [], undefined, undefined, {
        dumateEnabled: enabled,
      });
      toast('success', `DuMate 上游已${enabled ? '启用' : '停用'}（服务运行中即时生效）`);
      await load();
    } catch (e) {
      toast('error', '保存 DuMate 开关失败：' + String(e).slice(0, 120));
    } finally {
      setSaving(false);
    }
  };

  useEffect(() => {
    void load();
  }, []);

  const sourceEnabled = useMemo(
    () => models.some((m) => m.sources.some((s) => s.pool === 'dumate' && s.enabled)),
    [models],
  );
  // 与后端 sync_from_dumate / has_usable_accounts 同口径：启用且凭证可读才真正入池
  const usable = accounts.filter((a) => a.enabled && a.has_credential);

  const toggleAccount = async (a: DuMateAccountView) => {
    setToggling(a.id);
    try {
      await api.dumate.accountUpdate(a.id, { enabled: !a.enabled });
      toast('success', a.enabled ? '账号已停用，将从 DuMate 池移除' : '账号已启用，凭证可读时自动入池');
      await load();
    } catch (e) {
      toast('error', '账号状态更新失败：' + String(e).slice(0, 120));
    } finally {
      setToggling(null);
    }
  };

  return (
    <div className="space-y-4">
      <PageHeader title="DuMate 资源调度" desc="网页 Cookie 账号作为网关第七资源池；仅展示已验证模型与入池状态。" />
      <section className="card space-y-3 p-4" aria-labelledby="dumate-scope-title">
        <h2 id="dumate-scope-title" className="text-sm font-medium">入池范围</h2>
        <div className="flex flex-wrap items-center gap-2 text-xs">
          <Badge tone={enabled ? 'green' : 'amber'}>{enabled ? '上游已启用' : '上游未启用'}</Badge>
          <Badge tone={sourceEnabled ? 'green' : 'slate'}>{sourceEnabled ? '模型源可用' : '暂无可用模型源'}</Badge>
          <Badge tone={usable.length > 0 ? 'green' : 'slate'}>入池账号 {usable.length}</Badge>
          <span className="text-slate-500 dark:text-zinc-400">启用且凭证可读的账号自动入池；默认关闭，显式开启后本池才参与调度。</span>
        </div>
        <label className="flex cursor-pointer items-start gap-2.5 rounded-md px-1.5 py-1.5 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50">
          <input
            type="checkbox"
            className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
            checked={enabled}
            disabled={!poolFile || saving}
            onChange={(e) => setEnabled(e.target.checked)}
          />
          <span className="min-w-0">
            <span className="block text-xs text-slate-700 dark:text-zinc-200">启用 DuMate 上游</span>
            <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
              DuMate 目录模型与 dumate/ 前缀请求路由到网页 Cookie 账号池；关闭后所有协议（含 /v1/responses）
              不再选用本池，账号配置仍保留，随时可重新开启
            </span>
          </span>
        </label>
        <button
          type="button"
          className="btn-primary !px-3 !py-1 text-xs"
          disabled={!poolFile || saving}
          onClick={() => void saveSwitch()}
        >
          {saving ? '保存中…' : '保存开关'}
        </button>
        {accounts.length > 0 && (
          <ul className="divide-y divide-slate-100 text-xs dark:divide-zinc-800">
            {accounts.map((a) => (
              <li key={a.id} className="flex flex-wrap items-center gap-2 py-1.5">
                <span className="font-medium text-slate-700 dark:text-zinc-200">{a.name}</span>
                <code className="text-slate-400">{a.cookie_masked}</code>
                <Badge tone={a.has_credential ? 'green' : 'red'}>{a.has_credential ? '凭证已保存' : '凭证缺失'}</Badge>
                <button
                  type="button"
                  className="btn-ghost !px-2 !py-1 ml-auto"
                  disabled={toggling === a.id}
                  aria-pressed={a.enabled}
                  onClick={() => void toggleAccount(a)}
                >
                  {a.enabled ? '已入池（点击停用）' : '已停用（点击启用）'}
                </button>
              </li>
            ))}
          </ul>
        )}
        <p className="text-[11px] text-slate-400 dark:text-zinc-500">
          模型名前缀 <code>dumate/</code> 可锁定本池；锁池失败不跨池回退。本池开关默认关闭（安全 opt-in）。
          账号启停与 Cookie 更新在「账号管理」页维护，任何视图不回显完整 Cookie。
        </p>
      </section>
      <section className="card p-4" aria-labelledby="dumate-catalog-title">
        <h2 id="dumate-catalog-title" className="mb-2 text-sm font-medium">模型目录</h2>
        {loading ? <p className="flex items-center gap-2 text-xs text-slate-400"><Spinner className="h-3.5 w-3.5" /> 加载中…</p> : error ? (
          <div role="alert" className="text-xs text-rose-600 dark:text-rose-400">目录加载失败：{error}</div>
        ) : models.length === 0 ? (
          <p className="text-xs text-slate-400">暂无已验证模型；请确认网关服务已启动且账号可用。</p>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-left text-xs">
              <thead className="text-slate-400"><tr><th className="py-2">模型</th><th>倍率</th><th>上下文</th><th>最大输出</th><th>状态</th></tr></thead>
              <tbody>
                {models.map((m) => {
                  const source = m.sources.find((s) => s.pool === 'dumate');
                  return <tr key={m.id} className="border-t border-slate-100 dark:border-zinc-800"><td className="py-2"><code>{m.id}</code></td><td>{source?.rate ?? '—'}</td><td>{m.context_length ?? '—'}</td><td>{m.max_tokens ?? '—'}</td><td><Badge tone={source?.enabled ? 'green' : 'slate'}>{source?.enabled ? '可用' : '源不可用'}</Badge></td></tr>;
                })}
              </tbody>
            </table>
          </div>
        )}
        <p className="mt-2 text-[11px] text-slate-400 dark:text-zinc-500">倍率未知显示「—」；目录只列七个已有真机证据模型（model-text / deepseek-v4-pro / deepseek-v41-flash / glm-53 / glm-53-flash / kimi-k31 / qwen38-flash）。dm-auto-model/* 等仅为上游别名，属未验证候选，不在本地目录与网关放行名单内。</p>
      </section>
    </div>
  );
}
