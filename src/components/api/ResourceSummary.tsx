/**
 * 全局 API 管理 · 资源总览与 nodes 调度链。
 * 全局与 per_model 共用 DispatchChainEditor；隐藏旧字段随整对象保存原样带回。
 * 节点健康复用下方六池已加载的 pool_list / 账号 / 自定义模型快照，不另造健康 API。
 */
import { useEffect, useId, useRef, useState, type PointerEvent as ReactPointerEvent, type ReactNode } from 'react';
import { ArrowDown, ArrowUp, Blocks, Bot, Boxes, Globe, GripVertical, Layers, Server, SlidersHorizontal, X } from 'lucide-react';
import { Badge } from '../ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { fmtCredits } from '../../lib/format';
import { isPoolVisible } from '../../lib/appVisibility';
import { computePoolMetrics, type PoolMetrics } from './poolMetrics';
import {
  canonicalModelId,
  DISPATCH_NODE_LABELS,
  dropNode,
  globalNodes,
  modelNodes,
  withGlobalNodes,
  withModelNodes,
  withoutModelNodes,
} from './dispatchNodes';
import type {
  AccountView,
  ApiPoolFile,
  BuddyAiAccountView,
  CodeartsAccountView,
  CustomModel,
  DispatchNode,
  DispatchPolicy,
  ModelCooldownSnapshot,
  QoderAccountView,
  TagView,
  WorkBuddyAccountView,
} from '../../types';

function Row({ label, value }: { label: string; value: ReactNode }) {
  return (
    <div className="flex items-center justify-between gap-2 text-xs">
      <span className="text-slate-400 dark:text-zinc-500">{label}</span>
      <span className="tabular-nums text-slate-700 dark:text-zinc-200">{value}</span>
    </div>
  );
}

/** 未入池账号提示行（issue #186）。 */
function UnpooledRow({ total, pooled }: { total: number; pooled: number }) {
  if (total <= pooled) return null;
  return (
    <Row
      label="未入池账号"
      value={
        <span className="text-amber-600 dark:text-amber-400">
          {total - pooled} 个（未勾选入池、被分组/标签筛选拦截，或无凭证/已停用）
        </span>
      }
    />
  );
}

/** 摘要展示既有池内策略；策略控件已移除，只读展示不会在策略中心形成旧入口。 */
const STRATEGY_LABELS: Record<string, string> = {
  expire_first: '积分先过期优先',
  credit_first: '剩余积分多优先',
  random: '随机',
  weighted: '三因子加权随机',
  p2c: 'P2C 随机二选一',
  fair_rotation: '加权公平轮转',
};

const selectCls =
  'h-8 rounded-md border border-slate-200 bg-white px-2 text-xs text-slate-700 outline-none focus-visible:border-brand-500 focus-visible:ring-2 focus-visible:ring-brand-500/30 disabled:opacity-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200';
const inputCls =
  'h-8 w-full min-w-0 rounded-md border border-slate-200 bg-white px-2 text-xs text-slate-700 outline-none placeholder:text-slate-400 focus-visible:border-brand-500 focus-visible:ring-2 focus-visible:ring-brand-500/30 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200';
const dangerHoverCls = 'hover:border-rose-300 hover:text-rose-500 dark:hover:border-rose-800 dark:hover:text-rose-400';
const controlCls =
  'inline-flex h-7 min-w-[28px] items-center justify-center rounded-md border border-slate-200 px-2 text-xs text-slate-600 transition-colors hover:border-brand-300 hover:text-brand-600 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500/40 disabled:cursor-not-allowed disabled:opacity-40 dark:border-zinc-700 dark:text-zinc-300 dark:hover:border-brand-500 dark:hover:text-brand-400';

interface NodeHealth {
  label: string;
  detail: string;
  tone: 'green' | 'amber' | 'slate';
}

interface ChainEditorProps {
  scope: string;
  nodes: DispatchNode[];
  health: Record<DispatchNode, NodeHealth>;
  disabled?: boolean;
  onSave: (nodes: DispatchNode[]) => Promise<void>;
}

/** 全局 / per_model 共用的原生节点编辑器：按钮排序是键盘路径，拖拽是补充。 */
function DispatchChainEditor({ scope, nodes, health, disabled, onSave }: ChainEditorProps) {
  const [dragging, setDragging] = useState<DispatchNode | null>(null);
  const [dropTarget, setDropTarget] = useState<DispatchNode | null>(null);
  // 落点在目标上半 / 下半：指示线与实际插入位置必须一致
  const [dropAfter, setDropAfter] = useState(false);
  const addId = useId();
  const remaining = (Object.keys(health) as DispatchNode[]).filter((node) => !nodes.includes(node));

  const save = (next: DispatchNode[]) => {
    if (!disabled) void onSave(next).catch(() => {});
  };
  // 拖拽用 Pointer Events（同 GeneralSettingsPanel）：Tauri Windows 端 dragDropEnabled
  // 默认开启，原生文件拖放处理器拦截 HTML5 DnD，draggable 在真实窗口里不可用
  const listRef = useRef<HTMLOListElement>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => dragCleanupRef.current?.(), []);
  const beginDrag = (node: DispatchNode) => (e: ReactPointerEvent) => {
    if (disabled || e.button !== 0) return;
    e.preventDefault();
    let target: DispatchNode | null = null;
    let after = false;
    setDragging(node);
    const finish = (commit: boolean) => {
      setDragging(null);
      setDropTarget(null);
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onCancel);
      dragCleanupRef.current = null;
      if (commit && target) {
        const next = dropNode(nodes, node, target, after);
        if (next.some((n, i) => n !== nodes[i])) save(next);
      }
    };
    const onMove = (ev: PointerEvent) => {
      // 按键已抬起却没收到 pointerup（焦点被抢走）：取消，不落盘
      if (ev.buttons === 0) { finish(false); return; }
      listRef.current?.querySelectorAll<HTMLElement>('[data-node]').forEach((el) => {
        const r = el.getBoundingClientRect();
        if (ev.clientY >= r.top && ev.clientY < r.bottom) {
          const key = el.dataset.node as DispatchNode;
          target = key === node ? null : key;
          after = ev.clientY > r.top + r.height / 2;
          setDropTarget(target);
          setDropAfter(after);
        }
      });
    };
    const onUp = () => finish(true);
    const onCancel = () => finish(false);
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onCancel);
    dragCleanupRef.current = () => finish(false);
  };
  const move = (from: number, to: number) => {
    const next = [...nodes];
    const [node] = next.splice(from, 1);
    next.splice(to, 0, node);
    save(next);
  };

  return (
    <div className="space-y-2" data-dispatch-scope={scope}>
      <div className="flex flex-wrap items-center gap-2">
        <label className="sr-only" htmlFor={addId}>为{scope}添加调度节点</label>
        <select
          id={addId}
          className={`${selectCls} max-w-full`}
          value=""
          disabled={disabled || remaining.length === 0}
          onChange={(e) => {
            const node = e.target.value as DispatchNode;
            if (remaining.includes(node)) save([...nodes, node]);
          }}
        >
          <option value="">{remaining.length ? '添加节点…' : '全部节点已入链'}</option>
          {remaining.map((node) => (
            <option key={node} value={node}>{DISPATCH_NODE_LABELS[node]} · {health[node].label}</option>
          ))}
        </select>
        <span className="text-[11px] text-slate-400 dark:text-zinc-500">
          链首优先；也可拖动排序，或用上移 / 下移按钮。
        </span>
      </div>
      {nodes.length === 0 ? (
        <p className="rounded-md border border-dashed border-slate-200 px-3 py-2 text-xs text-slate-500 dark:border-zinc-700 dark:text-zinc-400">
          空链等同 [auto]：对其余可用池智能兜底。
        </p>
      ) : (
        <ol ref={listRef} className="space-y-2" aria-label={`${scope}调度节点链`}>
          {nodes.map((node, i) => (
            <li
              key={node}
              data-node={node}
              className={`flex flex-wrap items-center gap-2 rounded-lg border p-2 focus-within:ring-2 focus-within:ring-brand-500/30 sm:flex-nowrap ${dropTarget === node ? (dropAfter ? 'border-b-2 border-b-brand-500' : 'border-t-2 border-t-brand-500') : 'border-slate-200 dark:border-zinc-700'} ${dragging === node ? 'opacity-60' : ''}`}
            >
              <span aria-hidden="true" onPointerDown={beginDrag(node)}
                className="cursor-grab touch-none select-none text-slate-300 active:cursor-grabbing dark:text-zinc-600">
                <GripVertical size={16} />
              </span>
              <span className="w-5 shrink-0 text-xs tabular-nums text-slate-400">{i + 1}</span>
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-xs font-medium text-slate-800 dark:text-zinc-100">{DISPATCH_NODE_LABELS[node]}</span>
                  {node !== 'auto' && <Badge tone={health[node].tone} className="max-w-full whitespace-normal text-left">{health[node].label}</Badge>}
                </div>
                <p className="mt-1 text-[11px] text-slate-500 dark:text-zinc-400">{health[node].detail}</p>
              </div>
              <div className="flex shrink-0 items-center gap-1">
                <button type="button" className={`${controlCls} aria-disabled:cursor-not-allowed aria-disabled:opacity-40`}
                  disabled={disabled} aria-disabled={i === 0}
                  aria-label={`上移${DISPATCH_NODE_LABELS[node]}，当前第${i + 1}位，共${nodes.length}位${i === 0 ? '，已到链首' : ''}`}
                  onClick={() => { if (i > 0) move(i, i - 1); }}><ArrowUp size={14} aria-hidden="true" /></button>
                <button type="button" className={`${controlCls} aria-disabled:cursor-not-allowed aria-disabled:opacity-40`}
                  disabled={disabled} aria-disabled={i === nodes.length - 1}
                  aria-label={`下移${DISPATCH_NODE_LABELS[node]}，当前第${i + 1}位，共${nodes.length}位${i === nodes.length - 1 ? '，已到链尾' : ''}`}
                  onClick={() => { if (i < nodes.length - 1) move(i, i + 1); }}><ArrowDown size={14} aria-hidden="true" /></button>
                <button type="button" className={`${controlCls} ${dangerHoverCls}`} disabled={disabled}
                  aria-label={`从调度链删除${DISPATCH_NODE_LABELS[node]}`}
                  onClick={() => save(nodes.filter((_, index) => index !== i))}><X size={14} aria-hidden="true" /></button>
              </div>
            </li>
          ))}
        </ol>
      )}
      <span className="sr-only" aria-live="polite">{nodes.map((node) => DISPATCH_NODE_LABELS[node]).join('，') || '空链，等同 auto'}</span>
    </div>
  );
}

function poolNodeHealth(
  h: PoolMetrics['dispatchHealth']['trae'],
  enabled: boolean,
  kind: 'pool' | 'custom',
  customCount = 0,
): NodeHealth {
  if (kind === 'custom') {
    return enabled
      ? { label: `启用上游 ${customCount}`, detail: `${customCount} 个启用自定义上游；熔断/连通性以请求结果为准`, tone: 'green' }
      : { label: '无启用自定义上游', detail: '无启用自定义上游', tone: 'slate' };
  }
  if (!enabled) return { label: '开关关闭', detail: '开关关闭：该上游未启用', tone: 'slate' };
  if (h.pooled === 0) return { label: '无入池账号 / 凭证', detail: '无入池账号或可用凭证（检查白名单 / 分组 / 标签 / 登录态）', tone: 'slate' };
  if (h.healthy === 0) return { label: '无健康账号', detail: `无健康账号：${h.unavailable} 个账号禁用 / 冷却 / 需重新登录`, tone: 'amber' };
  const reasons: string[] = [];
  const otherCredit = h.creditBlocked - h.reserveBlocked;
  if (h.reserveBlocked) reasons.push(`${h.reserveBlocked} 个受 credit_reserve 排除`);
  if (otherCredit) reasons.push(`${otherCredit} 个零积分/积分过期（credit_reserve）`);
  if (h.unknown) reasons.push(`${h.unknown} 个积分快照未知`);
  if (h.available > 0) {
    return {
      label: `可用账号 ${h.available}`,
      detail: `可用账号 ${h.available} / 池内 ${h.pooled}${reasons.length ? `；${reasons.join('；')}` : ''}`,
      tone: 'green',
    };
  }
  if (h.unknown > 0) {
    return {
      label: '可用账号数未知',
      detail: `可用账号未知：健康 ${h.healthy}；${reasons.join('；')}（快照未知不判健康）`,
      tone: 'slate',
    };
  }
  return {
    label: '当前快照全部不可调度',
    detail: `不可用：${reasons.join('；') || '账号均不可调度'}`,
    tone: 'amber',
  };
}

function DispatchCenterCard({
  pool,
  accounts,
  wbAccounts,
  qoderAccounts,
  buddyAiAccounts,
  codeartsAccounts,
  customModels,
  tags,
  loadErrors,
  healthLoading,
}: {
  pool: ApiPoolFile | null;
  accounts: AccountView[];
  wbAccounts: WorkBuddyAccountView[];
  qoderAccounts: QoderAccountView[];
  buddyAiAccounts: BuddyAiAccountView[];
  codeartsAccounts: CodeartsAccountView[];
  customModels: CustomModel[];
  tags: TagView[];
  loadErrors: string[];
  healthLoading: boolean;
}) {
  const toast = useAppStore((s) => s.pushToast);
  const [policy, setPolicy] = useState<DispatchPolicy | null>(null);
  const [policyError, setPolicyError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [retrySave, setRetrySave] = useState<(() => Promise<void>) | null>(null);
  const [reloadSeq, setReloadSeq] = useState(0);
  const [saving, setSaving] = useState(false);
  const [newModel, setNewModel] = useState('');
  const [reserveDraft, setReserveDraft] = useState<string | null>(null);
  const saveSeqRef = useRef(0);

  useEffect(() => {
    let active = true;
    setPolicy(null);
    setPolicyError(null);
    setSaveError(null);
    api.apiServer.dispatchPolicyGet().then((value) => {
      if (active) setPolicy(value);
    }).catch((e) => {
      if (active) {
        const message = `调度策略读取失败：${String(e).slice(0, 160)}`;
        setPolicyError(message);
        toast('error', message);
      }
    });
    return () => { active = false; };
  }, [reloadSeq, toast]);

  const savePolicy = async (nextPolicy: DispatchPolicy) => {
    const seq = ++saveSeqRef.current;
    setSaving(true);
    setSaveError(null);
    try {
      const saved = await api.apiServer.dispatchPolicySet(nextPolicy);
      if (seq === saveSeqRef.current) {
        setPolicy(saved);
        setRetrySave(null);
        toast('success', '调度策略已保存，运行中网关即时生效');
      }
    } catch (e) {
      if (seq === saveSeqRef.current) {
        const message = `调度策略保存失败：${String(e).slice(0, 160)}`;
        setSaveError(message);
        setRetrySave(() => () => savePolicy(nextPolicy));
        toast('error', message);
      }
      throw e;
    } finally {
      if (seq === saveSeqRef.current) setSaving(false);
    }
  };

  const reserveChanged = reserveDraft != null
    && reserveDraft.trim() !== ''
    && /^\d+(\.\d+)?$/.test(reserveDraft.trim())
    && Number(reserveDraft) !== policy?.reserve_credits;
  const reserveValid = reserveDraft == null || reserveDraft.trim() === '' || /^\d+(\.\d+)?$/.test(reserveDraft.trim());
  const globalChain = policy ? globalNodes(policy) : [];
  const modelChains = policy ? Object.entries(policy.per_model) : [];

  if (!policy) {
    if (!policyError) return <div className="card p-4 text-xs text-slate-400">调度策略读取中…</div>;
    return (
      <div className="card p-4" role="alert">
        <div className="mb-2 flex items-center gap-2">
          <SlidersHorizontal size={16} className="text-slate-400" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">调度策略中心</span>
          <Badge tone="red">读取失败</Badge>
        </div>
        <p className="text-xs text-rose-600 dark:text-rose-400">{policyError}</p>
        <button type="button" className="btn-outline mt-3" onClick={() => setReloadSeq((n) => n + 1)}>重试</button>
      </div>
    );
  }

  const snapshotMetrics = computePoolMetrics(
    pool, accounts, wbAccounts, customModels, qoderAccounts, buddyAiAccounts, tags, codeartsAccounts,
    policy.reserve_credits,
  );
  const failed = (name: string) => loadErrors.some((error) => error.startsWith(name));
  const unknownHealth = (name: string): NodeHealth => ({
    label: '状态未知', detail: `状态未知：${name}加载失败，点击上方「重试加载状态」`, tone: 'slate',
  });
  const health: Record<DispatchNode, NodeHealth> = {
    trae: failed('Trae 账号') || failed('资源池') ? unknownHealth('Trae 账号') : poolNodeHealth(snapshotMetrics.dispatchHealth.trae, pool?.trae_enabled ?? true, 'pool'),
    buddy: failed('Buddy 账号') || failed('资源池') ? unknownHealth('Buddy 账号') : poolNodeHealth(snapshotMetrics.dispatchHealth.buddy, snapshotMetrics.buddyEnabled, 'pool'),
    'buddy-ai': failed('BuddyAI 国际账号') || failed('资源池') ? unknownHealth('BuddyAI 国际账号') : poolNodeHealth(snapshotMetrics.dispatchHealth.buddyAi, snapshotMetrics.buddyAiEnabled, 'pool'),
    qoder: failed('Qoder 账号') || failed('资源池') ? unknownHealth('Qoder 账号') : poolNodeHealth(snapshotMetrics.dispatchHealth.qoder, snapshotMetrics.qoderEnabled, 'pool'),
    codearts: failed('CodeArts 账号') || failed('资源池') ? unknownHealth('CodeArts 账号') : poolNodeHealth(snapshotMetrics.dispatchHealth.codearts, snapshotMetrics.codeartsEnabled, 'pool'),
    custom: failed('自定义模型') ? unknownHealth('自定义模型') : poolNodeHealth(snapshotMetrics.dispatchHealth.trae, snapshotMetrics.customEnabledCount > 0, 'custom', snapshotMetrics.customEnabledCount),
    auto: { label: 'auto 智能兜底', detail: '对其余可用池智能兜底：积分先到期优先 → 免费 / 倍率小优先 → 剩余积分多优先。', tone: 'slate' },
  };
  if (healthLoading) {
    for (const node of ['trae', 'buddy', 'buddy-ai', 'qoder', 'codearts', 'custom'] as const) {
      health[node] = { label: '状态加载中', detail: '状态加载中：等待账号与积分快照', tone: 'slate' };
    }
  }

  const saveGlobal = async (nodes: DispatchNode[]) => {
    if (policy) await savePolicy(withGlobalNodes(policy, nodes));
  };
  const saveModel = async (model: string, nodes: DispatchNode[]) => {
    if (policy) await savePolicy(withModelNodes(policy, model, nodes));
  };

  return (
    <div className="card p-4">
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <SlidersHorizontal size={16} className="text-brand-500" />
        <h3 className="text-sm font-medium text-slate-800 dark:text-zinc-100">调度策略中心</h3>
        {saving && <span role="status" className="text-[11px] text-slate-400">保存中…</span>}
        <span className="ml-auto text-[11px] text-slate-400">保存后运行中网关即时生效</span>
      </div>
      <p className="mb-3 text-xs text-slate-500 dark:text-zinc-400">
        仅使用节点链：从左到右取首个健康池，其余节点作为后续移交顺序；空链等同 [auto]。
      </p>
      {saveError && (
        <div role="alert" className="mb-3 rounded-md border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700 dark:border-rose-900 dark:bg-rose-950/30 dark:text-rose-300">
          <p>{saveError}。本次修改未生效，可直接重试。</p>
          {retrySave && <button type="button" className="btn-outline mt-2" onClick={() => void retrySave().catch(() => {})}>重试保存</button>}
        </div>
      )}
      <div className="space-y-3 border-t border-slate-100 pt-3 dark:border-zinc-800">
        <div>
          <h4 className="mb-2 text-xs font-medium text-slate-700 dark:text-zinc-200">全局节点链</h4>
          <DispatchChainEditor scope="全局" nodes={globalChain} health={health} disabled={saving}
            onSave={(nodes) => saveGlobal(nodes)} />
        </div>
        <div className="border-t border-slate-100 pt-3 dark:border-zinc-800">
          <h4 className="mb-2 text-xs font-medium text-slate-700 dark:text-zinc-200">模型节点链（per_model）</h4>
          <p className="mb-2 text-[11px] text-slate-500 dark:text-zinc-400">
            模型链严格按所写顺序执行，不做 smart 重排，也不自动补尾（issue #239）。模型名按 canonical_id（去空白、转小写）匹配。
          </p>
          {modelChains.length === 0 && <p className="mb-2 text-[11px] text-slate-400">暂无模型链，全部模型使用全局链。</p>}
          <div className="space-y-3">
            {modelChains.map(([model]) => {
              const nodes = modelNodes(policy, model);
              return (
                <div key={model} className="rounded-md border border-slate-100 p-3 dark:border-zinc-800">
                  <div className="mb-2 flex flex-wrap items-center gap-2">
                    <span className="min-w-0 flex-1 truncate font-mono text-xs text-slate-700 dark:text-zinc-200" title={model}>{model}</span>
                    <button type="button" className={`${controlCls} ${dangerHoverCls}`} disabled={saving}
                      aria-label={`删除模型${model}的节点链`}
                      onClick={() => void savePolicy(withoutModelNodes(policy, model)).catch(() => {})}>
                      <X size={14} aria-hidden="true" /><span className="ml-1">删除模型链</span>
                    </button>
                  </div>
                  <DispatchChainEditor scope={`模型 ${model}`} nodes={nodes} health={health} disabled={saving}
                    onSave={(nodes) => saveModel(model, nodes)} />
                </div>
              );
            })}
          </div>
          <div className="mt-3 flex flex-wrap items-end gap-2">
            <div className="min-w-0 flex-1">
              <label className="label" htmlFor="new-dispatch-model">模型 ID</label>
              <input id="new-dispatch-model" className={inputCls} placeholder="如 gpt-4.1"
                value={newModel} onChange={(e) => setNewModel(e.target.value)} />
            </div>
            <button type="button" className={controlCls} disabled={saving || !newModel.trim() || Boolean(policy.per_model[canonicalModelId(newModel)])}
              onClick={() => {
                const model = canonicalModelId(newModel);
                if (!model || policy.per_model[model]) return;
                void savePolicy(withModelNodes(policy, model, [])).then(() => setNewModel('')).catch(() => {});
              }}>
              添加模型链
            </button>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-x-6 gap-y-3 border-t border-slate-100 pt-3 text-xs dark:border-zinc-800">
          <label className="flex items-center gap-2 text-slate-500 dark:text-zinc-400"
            title="/v1/models 为多源同名模型附带池前缀别名，客户端可用前缀点名指定池；该池不可用时直接报错。">
            <input type="checkbox" className="h-5 w-5" checked={policy.model_source_labels}
              disabled={saving} onChange={(e) => void savePolicy({ ...policy, model_source_labels: e.target.checked }).catch(() => {})} />
            模型目录标注来源池
          </label>
          <label className="flex flex-wrap items-center gap-2 text-slate-500 dark:text-zinc-400"
            title="全局默认值：剩余积分低于或等于该值的账号暂停调度；0 = 关闭。各应用「资源调度-调度参数」页可为本池单独设置，未设置的池跟随此值。">
            <span>账号保留剩余积分（全局默认）</span>
            <input type="number" className={`${selectCls} w-24`} min={0} step={1}
              value={reserveDraft ?? String(policy.reserve_credits)} disabled={saving}
              onChange={(e) => setReserveDraft(e.target.value)}
              onBlur={() => {
                if (reserveDraft == null) return;
                if (!reserveValid) { setReserveDraft(null); return; }
                const value = reserveDraft.trim();
                if (value && reserveChanged) void savePolicy({ ...policy, reserve_credits: Number(value) }).catch(() => {});
                setReserveDraft(null);
              }} />
            <span>积分</span>
            {!reserveValid && <span role="alert" className="text-rose-600 dark:text-rose-400">请输入非负数字；留空不保存。</span>}
          </label>
        </div>
        <p className="text-[11px] text-slate-400 dark:text-zinc-500">
          节点状态来自已加载账号与积分快照，不等于网关实时健康探测；快照未知或未加载时显示未知。
        </p>
      </div>
    </div>
  );
}

export default function ResourceSummary() {
  const settings = useAppStore((s) => s.settings);
  const [pool, setPool] = useState<ApiPoolFile | null>(null);
  const [accounts, setAccounts] = useState<AccountView[]>([]);
  const [wbAccounts, setWbAccounts] = useState<WorkBuddyAccountView[]>([]);
  const [qoderAccounts, setQoderAccounts] = useState<QoderAccountView[]>([]);
  const [buddyAiAccounts, setBuddyAiAccounts] = useState<BuddyAiAccountView[]>([]);
  const [codeartsAccounts, setCodeartsAccounts] = useState<CodeartsAccountView[]>([]);
  const [tags, setTags] = useState<TagView[]>([]);
  const [customModels, setCustomModels] = useState<CustomModel[]>([]);
  const [loadErrors, setLoadErrors] = useState<string[]>([]);
  const [healthLoading, setHealthLoading] = useState(true);
  const [reloadSeq, setReloadSeq] = useState(0);
  // issue #289：模型级冷却快照（15s 轮询；内存态随窗口到期/重启消失，空数组即全恢复）
  const [modelCooldowns, setModelCooldowns] = useState<ModelCooldownSnapshot[]>([]);

  useEffect(() => {
    let active = true;
    const load = () => api.apiServer.modelCooldowns().then((v) => { if (active) setModelCooldowns(v); }).catch(() => {});
    load();
    const timer = window.setInterval(load, 15_000);
    return () => { active = false; window.clearInterval(timer); };
  }, []);

  useEffect(() => {
    let active = true;
    const tasks: Array<[string, Promise<unknown>, (value: never) => void]> = [
      ['资源池', api.apiServer.poolList(), setPool as (value: never) => void],
      ['Trae 账号', api.accounts.list(), setAccounts as (value: never) => void],
      ['Buddy 账号', api.workbuddy.accountsList(), setWbAccounts as (value: never) => void],
      ['Qoder 账号', api.qoder.accountsList(), setQoderAccounts as (value: never) => void],
      ['BuddyAI 国际账号', api.buddyai.accountsList(), setBuddyAiAccounts as (value: never) => void],
      ['CodeArts 账号', api.codearts.accountsList(), setCodeartsAccounts as (value: never) => void],
      ['标签', api.tags.list(), setTags as (value: never) => void],
      ['自定义模型', api.apiServer.customModelsList(), setCustomModels as (value: never) => void],
    ];
    setLoadErrors([]);
    setHealthLoading(true);
    const pending = new Set(tasks.map(([name]) => name));
    for (const [name, promise, setValue] of tasks) {
      promise.then((value) => { if (active) setValue(value as never); }).catch((e) => {
        if (active) setLoadErrors((errors) => [...errors, `${name}：${String(e).slice(0, 120)}`]);
      }).finally(() => {
        pending.delete(name);
        if (active && pending.size === 0) setHealthLoading(false);
      });
    }
    return () => { active = false; };
  }, [reloadSeq]);

  // reserveCredits 不传（保持默认 0，2026-12 复审 Info 收口）：顶层 metrics 位于
  // policy state 声明之前无法取值；其 dispatchHealth 当前无消费者（健康卡走下方
  // snapshotMetrics :363 已传 policy.reserve_credits）——将来消费顶层 dispatchHealth
  // 时必须改由 snapshotMetrics 或提升 policy 读取，勿留默认 0 语义
  const metrics = computePoolMetrics(pool, accounts, wbAccounts, customModels, qoderAccounts, buddyAiAccounts, tags, codeartsAccounts);
  const buddyStrategyText = pool?.wb_strategy ? (STRATEGY_LABELS[pool.wb_strategy] ?? pool.wb_strategy) : '加权公平轮转（默认）';
  const qoderStrategyText = pool?.qoder_strategy ? (STRATEGY_LABELS[pool.qoder_strategy] ?? pool.qoder_strategy) : pool?.strategy ? `跟随 Trae 池（${STRATEGY_LABELS[pool.strategy] ?? pool.strategy}）` : '—';
  const buddyAiStrategyText = pool?.buddy_ai_strategy ? (STRATEGY_LABELS[pool.buddy_ai_strategy] ?? pool.buddy_ai_strategy) : pool?.strategy ? `跟随 Trae 池（${STRATEGY_LABELS[pool.strategy] ?? pool.strategy}）` : '—';
  const codeartsStrategyText = pool?.codearts_strategy ? (STRATEGY_LABELS[pool.codearts_strategy] ?? pool.codearts_strategy) : pool?.strategy ? `跟随 Trae 池（${STRATEGY_LABELS[pool.strategy] ?? pool.strategy}）` : '—';
  const customEnabled = customModels.filter((m) => m.enabled).length;

  return (
    <div className="space-y-4">
      <DispatchCenterCard pool={pool} accounts={accounts} wbAccounts={wbAccounts} qoderAccounts={qoderAccounts}
        buddyAiAccounts={buddyAiAccounts} codeartsAccounts={codeartsAccounts} customModels={customModels}
        tags={tags} loadErrors={loadErrors} healthLoading={healthLoading} />
      {loadErrors.length > 0 && (
        <div role="alert" className="rounded-md border border-amber-200 bg-amber-50 p-3 text-xs text-amber-800 dark:border-amber-900 dark:bg-amber-950/30 dark:text-amber-300">
          <p>节点状态数据不完整，相关池显示未知：{loadErrors.join('；')}</p>
          <button type="button" className="btn-outline mt-2" onClick={() => setReloadSeq((n) => n + 1)}>重试加载状态</button>
        </div>
      )}
      {/* 模型级冷却态（issue #289）：仅在有冷却中的模型时渲染。429「cooling down」
          即此处成因——上游模型级故障（排队/5xx），换账号无效，到期自动探测恢复 */}
      {modelCooldowns.length > 0 && (
        <div className="card p-4" role="status">
          <div className="mb-2 flex flex-wrap items-center gap-2">
            <Blocks size={16} className="text-amber-500" />
            <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">模型冷却中</span>
            <Badge tone="amber">{modelCooldowns.length} 个模型</Badge>
            <span className="ml-auto text-[11px] text-slate-400">Qoder 池模型级冷却（换账号无效）；到期自动放行探测，恢复即解除，无需操作</span>
          </div>
          <div className="space-y-1.5">
            {modelCooldowns.map((c) => (
              <div key={c.model} className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs" title={c.detail}>
                <span className="font-mono text-slate-700 dark:text-zinc-200">{c.model}</span>
                <Badge tone={c.kind === 'queued' ? 'amber' : c.kind === 'server' ? 'red' : 'slate'}>
                  {c.kind === 'queued' ? '上游排队/限流' : c.kind === 'server' ? '上游 5xx 异常' : c.kind === 'timeout' ? '首字超时' : '成因未知'}
                </Badge>
                <span className="tabular-nums text-slate-500 dark:text-zinc-400">剩余约 {c.remaining_secs}s</span>
                {c.at && <span className="text-slate-400 dark:text-zinc-500">最近探测 {c.at}</span>}
              </div>
            ))}
          </div>
        </div>
      )}
      <div className="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-3">
      {/* Trae 资源池摘要（应用隐藏时不渲染，数据照常统计） */}
      {isPoolVisible(settings, 'trae') && (
      <div className="card p-4">
        <div className="mb-3 flex items-center gap-2">
          <Server size={16} className="text-brand-500" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">Trae 资源池</span>
          {/* 对齐 Buddy/Qoder 卡口径：上游开关状态（原「可用/空池」与池成员数语义重复） */}
          <Badge tone={(pool?.trae_enabled ?? true) ? 'green' : 'slate'}>
            {(pool?.trae_enabled ?? true) ? '上游已启用' : '上游未启用'}
          </Badge>
        </div>
        <div className="space-y-1.5">
          <Row label="池内账号数" value={metrics.traePoolCount} />
          <Row
            label="可用积分"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {fmtCredits(metrics.traePoolCredits)}
              </span>
            }
          />
          <Row label="账号总数" value={metrics.traeAccountTotal} />
          <UnpooledRow total={metrics.traeAccountTotal} pooled={metrics.traePoolCount} />
          <Row
            label="积分总余额"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {fmtCredits(metrics.traeTotalCredits)}
              </span>
            }
          />
          <Row
            label="池内调度策略"
            value={pool?.strategy ? (STRATEGY_LABELS[pool.strategy] ?? pool.strategy) : '—'}
          />
          <Row label="消耗口径" value="通用积分（product_id 208）" />
        </div>
        <p className="mt-3 border-t border-slate-100 pt-2 text-[11px] text-slate-400 dark:border-zinc-800 dark:text-zinc-500">
          详情（账号池选择 / 分组筛选 / 模型目录）见 Trae「资源调度」页
        </p>
      </div>
      )}

      {/* Buddy 资源池摘要（应用隐藏时不渲染，数据照常统计） */}
      {isPoolVisible(settings, 'buddy') && (
      <div className="card p-4">
        <div className="mb-3 flex items-center gap-2">
          <Bot size={16} className="text-violet-500" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">Buddy 资源池</span>
          <Badge tone={metrics.buddyEnabled ? 'green' : 'slate'}>
            {metrics.buddyEnabled ? '上游已启用' : '上游未启用'}
          </Badge>
        </div>
        <div className="space-y-1.5">
          <Row label="池内账号数" value={metrics.buddyPoolCount} />
          <Row
            label="可用积分"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.buddyPoolCredits != null ? fmtCredits(metrics.buddyPoolCredits) : '未知'}
              </span>
            }
          />
          <Row label="账号总数" value={metrics.buddyAccountTotal} />
          <UnpooledRow total={metrics.buddyAccountTotal} pooled={metrics.buddyPoolCount} />
          <Row
            label="积分总余额"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.buddyTotalCredits != null ? fmtCredits(metrics.buddyTotalCredits) : '未知'}
              </span>
            }
          />
          <Row label="池内调度策略" value={buddyStrategyText} />
          <Row label="消耗口径" value="Buddy 积分（按模型倍率）" />
        </div>
        <p className="mt-3 border-t border-slate-100 pt-2 text-[11px] text-slate-400 dark:border-zinc-800 dark:text-zinc-500">
          <Layers size={11} className="mr-1 inline" />
          详情（上游开关 / 模型目录 / 账号池）见 Buddy「资源调度」页
        </p>
      </div>
      )}

      {/* Qoder 资源池摘要（应用隐藏时不渲染，数据照常统计） */}
      {isPoolVisible(settings, 'qoder') && (
      <div className="card p-4">
        <div className="mb-3 flex items-center gap-2">
          <Boxes size={16} className="text-emerald-500" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">Qoder 资源池</span>
          <Badge tone={metrics.qoderEnabled ? 'green' : 'slate'}>
            {metrics.qoderEnabled ? '上游已启用' : '上游未启用'}
          </Badge>
        </div>
        <div className="space-y-1.5">
          <Row label="池内账号数" value={metrics.qoderPoolCount} />
          <Row
            label="可用积分"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.qoderPoolCredits != null ? fmtCredits(metrics.qoderPoolCredits) : '未知'}
              </span>
            }
          />
          <Row label="账号总数" value={metrics.qoderAccountTotal} />
          <UnpooledRow total={metrics.qoderAccountTotal} pooled={metrics.qoderPoolCount} />
          <Row
            label="积分总余额"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.qoderTotalCredits != null ? fmtCredits(metrics.qoderTotalCredits) : '未知'}
              </span>
            }
          />
          <Row label="池内调度策略" value={qoderStrategyText} />
          <Row label="消耗口径" value="Qoder 通用 credits" />
        </div>
        <p className="mt-3 border-t border-slate-100 pt-2 text-[11px] text-slate-400 dark:border-zinc-800 dark:text-zinc-500">
          <Layers size={11} className="mr-1 inline" />
          详情（上游开关 / 模型目录 / 账号清单）见 Qoder「资源调度」页
        </p>
      </div>
      )}

      {/* BuddyAI 国际资源池摘要（应用隐藏时不渲染，数据照常统计） */}
      {isPoolVisible(settings, 'buddy-ai') && (
      <div className="card p-4">
        <div className="mb-3 flex items-center gap-2">
          <Globe size={16} className="text-cyan-500" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">BuddyAI 国际资源池</span>
          <Badge tone={metrics.buddyAiEnabled ? 'green' : 'slate'}>
            {metrics.buddyAiEnabled ? '上游已启用' : '上游未启用'}
          </Badge>
        </div>
        <div className="space-y-1.5">
          <Row label="池内账号数" value={metrics.buddyAiPoolCount} />
          <Row
            label="可用积分"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.buddyAiPoolCredits != null ? fmtCredits(metrics.buddyAiPoolCredits) : '未知'}
              </span>
            }
          />
          <Row label="账号总数" value={metrics.buddyAiAccountTotal} />
          <UnpooledRow total={metrics.buddyAiAccountTotal} pooled={metrics.buddyAiPoolCount} />
          <Row
            label="积分总余额"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.buddyAiTotalCredits != null ? fmtCredits(metrics.buddyAiTotalCredits) : '未知'}
              </span>
            }
          />
          <Row label="池内调度策略" value={buddyAiStrategyText} />
          <Row label="消耗口径" value="BuddyAI 国际积分（按模型倍率）" />
        </div>
        <p className="mt-3 border-t border-slate-100 pt-2 text-[11px] text-slate-400 dark:border-zinc-800 dark:text-zinc-500">
          <Layers size={11} className="mr-1 inline" />
          详情（上游开关 / 模型目录 / 账号池）见 BuddyAI 国际「资源调度」页
        </p>
      </div>
      )}

      {/* CodeArts 资源池摘要（应用隐藏时不渲染，数据照常统计） */}
      {isPoolVisible(settings, 'codearts') && (
      <div className="card p-4">
        <div className="mb-3 flex items-center gap-2">
          <Layers size={16} className="text-orange-500" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">CodeArts 池</span>
          <Badge tone={metrics.codeartsEnabled ? 'green' : 'slate'}>
            {metrics.codeartsEnabled ? '上游已启用' : '上游未启用'}
          </Badge>
        </div>
        <div className="space-y-1.5">
          <Row label="池内账号数" value={metrics.codeartsPoolCount} />
          <Row
            label="可用积分"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.codeartsPoolCredits != null ? fmtCredits(metrics.codeartsPoolCredits) : '未知'}
              </span>
            }
          />
          <Row label="账号总数" value={metrics.codeartsAccountTotal} />
          <UnpooledRow total={metrics.codeartsAccountTotal} pooled={metrics.codeartsPoolCount} />
          <Row
            label="积分总余额"
            value={
              <span className="font-semibold text-amber-600 dark:text-amber-400">
                {metrics.codeartsTotalCredits != null ? fmtCredits(metrics.codeartsTotalCredits) : '未知'}
              </span>
            }
          />
          <Row label="池内调度策略" value={codeartsStrategyText} />
          <Row label="消耗口径" value="CodeArts 通用 credits" />
        </div>
        <p className="mt-3 border-t border-slate-100 pt-2 text-[11px] text-slate-400 dark:border-zinc-800 dark:text-zinc-500">
          <Layers size={11} className="mr-1 inline" />
          详情（上游开关 / 模型目录 / 账号清单）见 CodeArts「资源调度」页
        </p>
      </div>
      )}

      {/* 自定义模型池摘要（恒可见） */}
      <div className="card p-4">
        <div className="mb-3 flex items-center gap-2">
          <Blocks size={16} className="text-sky-500" />
          <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">自定义资源池</span>
          <Badge tone={metrics.customEnabledCount > 0 ? 'green' : 'slate'}>
            {metrics.customEnabledCount > 0 ? '调度中' : '无启用条目'}
          </Badge>
        </div>
        <div className="space-y-1.5">
          <Row label="启用模型数" value={metrics.customEnabledCount} />
          <Row label="模型总数" value={metrics.customModelTotal} />
          <Row label="消耗口径" value="上游自有计费" />
          <Row label="调度语义" value="模型名命中即直达" />
        </div>
        <p className="mt-3 border-t border-slate-100 pt-2 text-[11px] text-slate-400 dark:border-zinc-800 dark:text-zinc-500">
          <Blocks size={11} className="mr-1 inline" />
          详情（新增 / 编辑 / 启停）见「自定义模型」Tab
        </p>
      </div>
      </div>
    </div>
  );
}
