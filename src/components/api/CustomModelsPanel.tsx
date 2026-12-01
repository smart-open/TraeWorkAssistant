/**
 * 全局 API 管理 · 自定义模型（custom_models.json）
 * 列表方式维护 OpenAI 兼容自定义模型：名称（请求模型名，路由键）/ API 地址 / Key /
 * 其他字段（上下文长度 / 最大输出 / 图片支持 / 倍率 / 负载权重 / 备胎 / 备注 / 启用开关）。
 * 调度语义（v3）：同名多条 = 上游组（组内加权轮询 + 主备 failover + 熔断切换），
 * 作为第五资源池参与统一调度（默认候选序尾部兜底），custom/ 前缀锁池直达；
 * 数据源：custom_models_list / save / remove / custom_lb_status（熔断徽标）。
 * 子弹框（编辑/删除确认）沿用 Modal 叠加，onSubModalChange 上报供主弹窗屏蔽 ESC 双关。
 */
import { Fragment, useCallback, useEffect, useMemo, useState } from 'react';
import { Blocks, ChevronDown, ChevronRight, Pencil, Plus, Power, RefreshCw, Trash2 } from 'lucide-react';
import { Badge, Modal } from '../ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { maskApiKey } from '../../lib/format';
import type { CustomModel } from '../../types';

/** 新建/编辑表单初值（新增时 id 留空由后端生成 cm- id） */
const EMPTY_FORM: CustomModel = {
  id: '',
  name: '',
  base_url: '',
  api_key: '',
  vendor: '',
  enabled: true,
  context_length: 0,
  max_tokens: 0,
  supports_image: false,
  rate: 0,
  note: '',
  updated_at: 0,
  weight: 1,
  standby: false,
};

/** 常用供应商预设（datalist 建议，可自由输入其他值） */
const VENDOR_PRESETS = [
  'OpenAI',
  'Anthropic',
  'Google',
  'DeepSeek',
  '智谱AI',
  '月之暗面',
  '阿里云百炼（通义）',
  '火山方舟（豆包）',
  'MiniMax',
  '小米',
  '腾讯混元',
  '百度千帆',
  '硅基流动',
  'OpenRouter',
  'xAI',
  'Ollama',
  'Groq',
];

export default function CustomModelsPanel({
  onSubModalChange,
}: {
  /** 子弹框（编辑/删除确认）开关状态上报（主弹窗据此屏蔽 ESC 双关） */
  onSubModalChange?: (open: boolean) => void;
}) {
  const toast = useAppStore((s) => s.pushToast);
  const [models, setModels] = useState<CustomModel[]>([]);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  // 编辑弹框（新增与编辑共用；form.id 为空 = 新增）
  const [form, setForm] = useState<CustomModel | null>(null);
  const [deleteFor, setDeleteFor] = useState<CustomModel | null>(null);
  // 必填项内联校验错误（输入即清除）
  const [errors, setErrors] = useState<{ name?: string; base_url?: string }>({});
  // 连通性测试（「测试连接」按钮与「保存前强制测试」共用同一入口）
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<{ ok: boolean; msg: string } | null>(null);
  // 倍率输入框文本态（避免受控数字输入打断小数点输入）
  const [rateText, setRateText] = useState('');
  // 同名上游组折叠态（默认展开；键 = canonical 名称）
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  // 熔断状态快照（P3 可观测）：cm.id → 剩余冷却秒
  const [circuits, setCircuits] = useState<Map<string, number>>(new Map());

  const load = useCallback(async () => {
    setLoading(true);
    try {
      setModels(await api.apiServer.customModelsList());
      // 熔断快照并行刷新（失败静默——仅可观测徽标，不阻塞列表）
      try {
        const snap = await api.apiServer.customLbStatus();
        setCircuits(new Map(snap.map((s) => [s.id, s.cooling_secs])));
      } catch {
        setCircuits(new Map());
      }
    } catch {
      /* 保留空列表 */
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // 子弹框开关状态上报（供主弹窗屏蔽 ESC 双关）
  useEffect(() => {
    onSubModalChange?.(form != null || deleteFor != null);
  }, [form, deleteFor, onSubModalChange]);

  /** 同名多条按 canonical 名称分组（P1：同名多条 = 上游组展示） */
  const groups = useMemo(() => {
    const g: { key: string; members: CustomModel[] }[] = [];
    const idx = new Map<string, number>();
    for (const m of models) {
      const key = m.name.trim().toLowerCase();
      const i = idx.get(key);
      if (i != null) g[i].members.push(m);
      else {
        idx.set(key, g.length);
        g.push({ key, members: [m] });
      }
    }
    return g;
  }, [models]);

  const toggleGroup = (key: string) =>
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });

  /** 打开/关闭编辑弹框（同时清内联错误与测试结果） */
  const openForm = (f: CustomModel) => {
    setForm(f);
    setErrors({});
    setTestResult(null);
    setRateText(f.rate > 0 ? String(f.rate) : f.id ? '0' : '');
  };
  const closeForm = () => {
    setForm(null);
    setErrors({});
    setTestResult(null);
  };

  /** 必填项内联校验（空对象 = 通过） */
  const validate = (f: CustomModel) => ({
    name: f.name.trim() ? undefined : '请填写模型名称（请求模型名）',
    base_url: /^https?:\/\//.test(f.base_url.trim())
      ? undefined
      : 'API 地址必须以 http:// 或 https:// 开头',
  });

  /** 连通性测试：向上游发一条最小 chat 请求；保存前强制调用同一入口 */
  const runTest = async (): Promise<boolean> => {
    if (!form) return false;
    const errs = validate(form);
    if (errs.name || errs.base_url) {
      setErrors(errs);
      toast('error', '请先完善必填项再测试');
      return false;
    }
    setTesting(true);
    setTestResult(null);
    try {
      const msg = await api.apiServer.customModelTest({
        ...form,
        name: form.name.trim(),
        base_url: form.base_url.trim(),
      });
      setTestResult({ ok: true, msg });
      return true;
    } catch (e) {
      const msg = String(e).slice(0, 160);
      setTestResult({ ok: false, msg });
      toast('error', `测试不通过：${msg}`);
      return false;
    } finally {
      setTesting(false);
    }
  };

  /** 编辑模式跳测判定（审查修复）：连通性三要素（名/地址/Key）均未改动时
   *  跳过强制测试——上游临时宕机/欠费时仍可保存备注、权重、备胎等非连通性
   *  修改（否则连「禁用它」都无法保存）；新增或三要素任一变更仍强制测试 */
  const identityUnchanged = (f: CustomModel) => {
    if (!f.id) return false;
    const orig = models.find((x) => x.id === f.id);
    if (!orig) return false;
    const norm = (s: string) => s.trim().replace(/\/+$/, '');
    return (
      orig.name.trim().toLowerCase() === f.name.trim().toLowerCase() &&
      norm(orig.base_url) === norm(f.base_url) &&
      orig.api_key === f.api_key
    );
  };

  /** 保存（新增/编辑共用）：必填校验 → 强制连通性测试（不通过无法保存；编辑
   *  且连通性要素未变时可跳过，见 identityUnchanged）→ upsert */
  const save = async () => {
    if (!form) return;
    const errs = validate(form);
    if (errs.name || errs.base_url) {
      setErrors(errs);
      toast('error', '请完善必填项');
      return;
    }
    // 完全重复拦截（与后端 upsert 同口径：同名 + 同地址 + 同 Key = 无意义冗余；
    // 同名不同上游 = 合法上游组成员，放行并提示负载均衡语义）
    const norm = (s: string) => s.trim().replace(/\/+$/, '');
    const dup = models.find(
      (x) =>
        x.id !== form.id &&
        x.name.trim().toLowerCase() === form.name.trim().toLowerCase() &&
        norm(x.base_url) === norm(form.base_url) &&
        x.api_key === form.api_key,
    );
    if (dup) {
      toast('error', `保存失败：相同模型与上游地址/Key 的条目已存在（${dup.name}）`);
      return;
    }
    if (identityUnchanged(form)) {
      toast('info', '连通性要素未变更，已跳过测试');
    } else {
      const ok = await runTest();
      if (!ok) return;
    }
    setSaving(true);
    try {
      const next = await api.apiServer.customModelsSave({
        ...form,
        name: form.name.trim(),
        base_url: form.base_url.trim(),
        vendor: form.vendor.trim(),
      });
      setModels(next);
      closeForm();
      toast('success', form.id ? `模型「${form.name}」已更新` : `模型「${form.name}」已添加`);
    } catch (e) {
      toast('error', `保存失败：${String(e).slice(0, 120)}`);
    } finally {
      setSaving(false);
    }
  };

  /** 启用/禁用开关（整条 upsert 保存） */
  const toggleEnabled = async (m: CustomModel) => {
    try {
      const next = await api.apiServer.customModelsSave({ ...m, enabled: !m.enabled });
      setModels(next);
      toast('success', `模型「${m.name}」已${m.enabled ? '禁用' : '启用'}`);
    } catch (e) {
      toast('error', `状态更新失败：${String(e).slice(0, 120)}`);
    }
  };

  const confirmDelete = async () => {
    if (!deleteFor) return;
    const m = deleteFor;
    setDeleteFor(null);
    try {
      await api.apiServer.customModelsRemove(m.id);
      setModels((prev) => prev.filter((x) => x.id !== m.id));
      toast('success', `模型「${m.name}」已删除`);
    } catch (e) {
      toast('error', `删除失败：${String(e).slice(0, 120)}`);
    }
  };

  /** 待删除条目所在上游组成员数（单条 = 1；删除确认文案按组/单条区分后果） */
  const deleteGroupSize = deleteFor
    ? groups.find((g) => g.key === deleteFor.name.trim().toLowerCase())?.members.length ?? 1
    : 1;

  const set = <K extends keyof CustomModel>(k: K, v: CustomModel[K]) =>
    setForm((f) => (f ? { ...f, [k]: v } : f));

  /** 单条成员行（inGroup = 上游组成员行：名称列缩进展示主/备角色，组名由组头呈现） */
  const renderRow = (m: CustomModel, inGroup: boolean) => (
    <tr
      key={m.id}
      className="row-hover border-b border-slate-100 last:border-0 dark:border-zinc-800"
    >
      <td className="py-2 pr-4">
        <div className={`flex items-center gap-1.5 font-mono text-xs font-medium text-slate-700 dark:text-zinc-200 ${inGroup ? 'pl-4' : ''}`}>
          {inGroup ? (
            <>
              {m.standby ? (
                <Badge tone="amber" className="!px-1.5 !text-[10px]">备</Badge>
              ) : (
                <Badge tone="green" className="!px-1.5 !text-[10px]">主</Badge>
              )}
              {/* weight<=1 不显示徽标（旧数据显式存 0 时后端保存才归一 1，渲染端兜底防「权重×0」） */}
              {m.weight > 1 && <Badge tone="slate" className="!px-1.5 !text-[10px]">权重×{m.weight}</Badge>}
            </>
          ) : (
            <>
              {m.name}
              {m.vendor && <Badge tone="slate" className="ml-1.5 !px-1.5 !text-[10px]">{m.vendor}</Badge>}
            </>
          )}
        </div>
        {m.note && <div className="mt-0.5 max-w-48 truncate text-[11px] text-slate-400" title={m.note}>{m.note}</div>}
      </td>
      <td className="max-w-56 truncate py-2 pr-4 font-mono text-xs text-slate-500 dark:text-zinc-400" title={m.base_url}>
        {m.base_url}
      </td>
      <td className="py-2 pr-4 font-mono text-xs text-slate-500 dark:text-zinc-400">
        {m.api_key ? maskApiKey(m.api_key) : '—'}
      </td>
      <td className="py-2 pr-4 tabular-nums text-xs text-slate-500 dark:text-zinc-400">
        {m.context_length > 0 ? fmtK(m.context_length) : '—'}
        {' / '}
        {m.max_tokens > 0 ? fmtK(m.max_tokens) : '—'}
        {m.supports_image && (
          <Badge tone="blue" className="ml-1.5 !px-1.5 !text-[10px]">图片</Badge>
        )}
      </td>
      <td className="py-2 pr-4 text-xs text-slate-500 dark:text-zinc-400">
        {m.rate === 0 ? <Badge tone="green">免费</Badge> : `×${m.rate.toFixed(2)}`}
      </td>
      <td className="py-2 pr-4">
        <div className="flex items-center gap-1">
          {m.enabled ? <Badge tone="green">启用中</Badge> : <Badge tone="slate">已禁用</Badge>}
          {circuits.get(m.id) != null && (
            <Badge tone="amber" title="上游连续失败进入渐进冷却（成功即恢复），冷却期内组内选路自动跳过">
              熔断中 {circuits.get(m.id)}s
            </Badge>
          )}
        </div>
      </td>
      <td className="py-2">
        <div className="flex items-center gap-1">
          <button
            className="btn-ghost !p-1.5"
            title={m.enabled ? '禁用（禁用后该模型名回落 Trae/Buddy/Qoder/CodeArts 调度）' : '启用'}
            onClick={() => void toggleEnabled(m)}
          >
            <Power size={14} className={m.enabled ? 'text-emerald-500' : 'text-slate-400'} />
          </button>
          <button className="btn-ghost !p-1.5" title="编辑" onClick={() => openForm({ ...m })}>
            <Pencil size={14} />
          </button>
          <button className="btn-ghost !p-1.5" title="删除" onClick={() => setDeleteFor(m)}>
            <Trash2 size={14} className="text-rose-500" />
          </button>
        </div>
      </td>
    </tr>
  );

  return (
    <div className="card p-4">
      <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Blocks size={16} className="text-brand-500" />
          <h3 className="text-sm font-semibold text-slate-800 dark:text-zinc-100">自定义模型</h3>
          <span className="hidden text-xs text-slate-400 sm:inline">
            OpenAI 兼容上游 · 同名多条组成上游组（负载均衡轮询），参与统一调度（默认尾部兜底），custom/前缀锁池直达
          </span>
        </div>
        <div className="flex items-center gap-1">
          <button className="btn-ghost flex items-center gap-1 text-xs" onClick={() => void load()} disabled={loading}>
            <RefreshCw size={13} className={loading ? 'animate-spin' : ''} />
            刷新
          </button>
          <button className="btn-outline flex items-center gap-1 !px-3 text-xs" onClick={() => openForm({ ...EMPTY_FORM })}>
            <Plus size={14} />
            新建模型
          </button>
        </div>
      </div>

      {models.length === 0 ? (
        <p className="py-6 text-center text-sm text-slate-400">
          暂无自定义模型 — 点击「新建模型」接入任意 OpenAI 兼容 API（中转站 / 自建服务）；
          同名多条组成上游组负载均衡，参与统一调度，未命中回落 Trae/Buddy/Qoder/CodeArts
        </p>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <thead>
              <tr className="border-b border-slate-200 text-left text-xs text-slate-500 dark:border-zinc-700 dark:text-zinc-400">
                <th className="pb-2 pr-4 font-medium">模型名称</th>
                <th className="pb-2 pr-4 font-medium">API 地址</th>
                <th className="pb-2 pr-4 font-medium">Key</th>
                <th className="pb-2 pr-4 font-medium">上下文 / 最大输出</th>
                <th className="pb-2 pr-4 font-medium">倍率</th>
                <th className="pb-2 pr-4 font-medium">状态</th>
                <th className="pb-2 font-medium">操作</th>
              </tr>
            </thead>
            <tbody>
              {groups.map((g) => {
                const multi = g.members.length > 1;
                const isCollapsed = collapsed.has(g.key);
                const head = g.members[0];
                return (
                  <Fragment key={g.key}>
                    {multi ? (
                      <tr
                        className="row-hover cursor-pointer border-b border-slate-100 bg-slate-50/60 dark:border-zinc-800 dark:bg-zinc-800/40"
                        onClick={() => toggleGroup(g.key)}
                      >
                        <td className="py-2 pr-4" colSpan={7}>
                          {/* 可达性挂在 td 内层元素（role=button 挂 tr 会抹平行语义，
                              屏幕阅读器丢失表格行上下文） */}
                          <div
                            className="flex flex-wrap items-center gap-1.5 font-mono text-xs font-medium text-slate-700 dark:text-zinc-200"
                            role="button"
                            tabIndex={0}
                            aria-expanded={!isCollapsed}
                            aria-label={`上游组 ${head.name}（${g.members.length} 个上游），回车展开/收起`}
                            onKeyDown={(e) => {
                              if (e.key === 'Enter' || e.key === ' ') {
                                e.preventDefault();
                                toggleGroup(g.key);
                              }
                            }}
                          >
                            {isCollapsed ? <ChevronRight size={13} /> : <ChevronDown size={13} />}
                            {head.name}
                            {head.vendor && <Badge tone="slate" className="!px-1.5 !text-[10px]">{head.vendor}</Badge>}
                            <Badge tone="blue" className="!px-1.5 !text-[10px]">{g.members.length} 个上游</Badge>
                            <span className="text-[11px] font-normal text-slate-400">
                              同名多条 = 上游组 · 加权轮询负载均衡 · 失败自动切换
                            </span>
                          </div>
                        </td>
                      </tr>
                    ) : null}
                    {!multi || !isCollapsed
                      ? g.members.map((m) => renderRow(m, multi))
                      : null}
                  </Fragment>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {/* 新建/编辑弹框（共用；form.id 为空 = 新增） */}
      <Modal
        open={form != null}
        onClose={closeForm}
        title={form?.id ? `编辑自定义模型 · ${form.name}` : '新建自定义模型'}
        footer={
          <>
            <button className="btn-outline" onClick={closeForm}>取消</button>
            <button className="btn-outline" onClick={() => void runTest()} disabled={testing || saving}>
              {testing ? '测试中…' : '测试连接'}
            </button>
            <button className="btn-primary" onClick={() => void save()} disabled={saving || testing}>
              {saving ? '保存中…' : '保存'}
            </button>
          </>
        }
      >
        {form && (
          <div className="grid grid-cols-1 gap-3 text-sm sm:grid-cols-2">
            <label className="block sm:col-span-1">
              <span className="mb-1 block text-xs font-medium text-slate-500">
                模型名称 <span className="text-rose-500">*</span>
              </span>
              <input
                className={`input font-mono text-xs ${errors.name ? '!border-rose-400' : ''}`}
                placeholder="如 gpt-4o / deepseek-v3（客户端请求模型名）"
                value={form.name}
                onChange={(e) => {
                  set('name', e.target.value);
                  if (errors.name) setErrors((p) => ({ ...p, name: undefined }));
                }}
              />
              {errors.name ? (
                <span className="mt-1 block text-[11px] text-rose-500">{errors.name}</span>
              ) : (
                <span className="mt-1 block text-[11px] text-slate-400">
                  路由键：匹配时忽略大小写与首尾空格；同名多条将组成上游组，负载均衡轮询
                </span>
              )}
            </label>
            <label className="block sm:col-span-1">
              <span className="mb-1 block text-xs font-medium text-slate-500">
                API 地址 <span className="text-rose-500">*</span>
              </span>
              <input
                className={`input font-mono text-xs ${errors.base_url ? '!border-rose-400' : ''}`}
                placeholder="https://api.openai.com（含 /v1 亦可）"
                value={form.base_url}
                onChange={(e) => {
                  set('base_url', e.target.value);
                  if (errors.base_url) setErrors((p) => ({ ...p, base_url: undefined }));
                }}
              />
              {errors.base_url ? (
                <span className="mt-1 block text-[11px] text-rose-500">{errors.base_url}</span>
              ) : (
                <span className="mt-1 block text-[11px] text-slate-400">自动拼接 /v1/chat/completions</span>
              )}
            </label>
            <label className="block sm:col-span-2">
              <span className="mb-1 block text-xs font-medium text-slate-500">API Key（Bearer）</span>
              <input
                className="input font-mono text-xs"
                placeholder="sk-…（留空 = 不携带鉴权头）"
                value={form.api_key}
                onChange={(e) => set('api_key', e.target.value)}
              />
            </label>
            <label className="block">
              <span className="mb-1 block text-xs font-medium text-slate-500">上下文长度（0 = 未知）</span>
              <input
                type="number"
                min={0}
                className="input"
                value={form.context_length || ''}
                placeholder="如 128000"
                onChange={(e) => set('context_length', Math.max(0, parseInt(e.target.value) || 0))}
              />
            </label>
            <label className="block">
              <span className="mb-1 block text-xs font-medium text-slate-500">最大输出 tokens（0 = 未知）</span>
              <input
                type="number"
                min={0}
                className="input"
                value={form.max_tokens || ''}
                placeholder="如 16384"
                onChange={(e) => set('max_tokens', Math.max(0, parseInt(e.target.value) || 0))}
              />
            </label>
            <label className="block">
              <span className="mb-1 block text-xs font-medium text-slate-500">展示倍率（0 = 免费）</span>
              <input
                type="number"
                min={0}
                step="0.01"
                className="input"
                value={rateText}
                placeholder="如 0.78；0 标识免费"
                onChange={(e) => {
                  setRateText(e.target.value);
                  set('rate', Math.max(0, parseFloat(e.target.value) || 0));
                }}
              />
              <span className="mt-1 block text-[11px] text-slate-400">支持两位小数（如 0.01）；留空或 0 标识免费</span>
            </label>
            <label className="block">
              <span className="mb-1 block text-xs font-medium text-slate-500">供应商</span>
              <input
                className="input"
                list="vendor-presets"
                placeholder="选择或输入，如 DeepSeek"
                value={form.vendor}
                onChange={(e) => set('vendor', e.target.value)}
              />
              <datalist id="vendor-presets">
                {VENDOR_PRESETS.map((v) => (
                  <option key={v} value={v} />
                ))}
              </datalist>
              <span className="mt-1 block text-[11px] text-slate-400">展示用，可选预设或自由输入</span>
            </label>
            <label className="block">
              <span className="mb-1 block text-xs font-medium text-slate-500">负载权重（上游组）</span>
              <input
                type="number"
                min={1}
                max={100}
                className="input"
                value={form.weight || ''}
                placeholder="1"
                onChange={(e) => set('weight', Math.min(100, Math.max(1, parseInt(e.target.value) || 1)))}
              />
              <span className="mt-1 block text-[11px] text-slate-400">
                组内加权轮询分摊比例（默认 1）；同名多条时生效
              </span>
            </label>
            <label className="block sm:col-span-2">
              <span className="mb-1 block text-xs font-medium text-slate-500">备注</span>
              <input
                className="input"
                placeholder="如 中转站 A"
                value={form.note}
                onChange={(e) => set('note', e.target.value)}
              />
            </label>
            <div className="flex items-center gap-4 sm:col-span-2">
              <label className="flex items-center gap-2 text-xs text-slate-600 dark:text-zinc-300">
                <input
                  type="checkbox"
                  checked={form.enabled}
                  onChange={(e) => set('enabled', e.target.checked)}
                />
                启用（禁用后该模型名回落 Trae/Buddy/Qoder/CodeArts 调度）
              </label>
              <label className="flex items-center gap-2 text-xs text-slate-600 dark:text-zinc-300">
                <input
                  type="checkbox"
                  checked={form.supports_image}
                  onChange={(e) => set('supports_image', e.target.checked)}
                />
                支持图片输入
              </label>
              <label className="flex items-center gap-2 text-xs text-slate-600 dark:text-zinc-300">
                <input
                  type="checkbox"
                  checked={form.standby}
                  onChange={(e) => set('standby', e.target.checked)}
                />
                备胎（活跃条目全部失败/熔断时才启用）
              </label>
            </div>
            {testResult && (
              <div
                className={`rounded-md px-3 py-2 text-xs sm:col-span-2 ${
                  testResult.ok
                    ? 'bg-emerald-50 text-emerald-700 dark:bg-emerald-900/30 dark:text-emerald-300'
                    : 'bg-rose-50 text-rose-700 dark:bg-rose-900/30 dark:text-rose-300'
                }`}
              >
                {testResult.ok ? '✓ ' : '✗ '}
                {testResult.msg}
              </div>
            )}
          </div>
        )}
      </Modal>

      {/* 删除确认弹框（禁 window.confirm，红线） */}
      <Modal
        open={deleteFor != null}
        onClose={() => setDeleteFor(null)}
        title="删除自定义模型"
        footer={
          <>
            <button className="btn-outline" onClick={() => setDeleteFor(null)}>取消</button>
            <button className="btn-primary !bg-rose-600 hover:!bg-rose-500" onClick={() => void confirmDelete()}>
              确认删除
            </button>
          </>
        }
      >
        <div className="text-sm">
          确认删除模型「{deleteFor?.name}」？
          {/* 审查修复：组内成员删除需提示组语义——上游组仍由剩余成员承接流量，
              与单条删除「整个模型名回落统一调度」的后果不同 */}
          {deleteGroupSize > 1 ? (
            <div className="mt-1 text-xs text-amber-500">
              该模型名是上游组（{deleteGroupSize} 个上游），删除本条后仍有 {deleteGroupSize - 1} 条上游将继续以组内负载均衡承接请求。
            </div>
          ) : (
            <div className="mt-1 text-xs text-slate-400">删除后该模型名将回落 Trae/Buddy/Qoder/CodeArts 统一调度管线（如内置目录存在同名模型）。</div>
          )}
        </div>
      </Modal>
    </div>
  );
}

/** token 数缩写（128000 → 128K） */
function fmtK(n: number): string {
  return n >= 1000 ? `${Math.round((n / 1000) * 10) / 10}K` : String(n);
}
