import type { DispatchNode, DispatchPolicy } from '../../types';

export const DISPATCH_NODE_KEYS: readonly DispatchNode[] = [
  'trae', 'buddy', 'buddy-ai', 'qoder', 'codearts', 'custom', 'dumate', 'auto',
];

export const DISPATCH_NODE_LABELS: Record<DispatchNode, string> = {
  trae: 'Trae 池',
  buddy: 'Buddy 池',
  'buddy-ai': 'BuddyAI 国际池',
  qoder: 'Qoder 池',
  codearts: 'CodeArts 池',
  custom: '自定义上游池',
  dumate: 'DuMate 池',
  auto: 'auto 智能兜底',
};

const VALID_NODES = new Set<string>(DISPATCH_NODE_KEYS);

/** 后端 canonical_id 口径：去首尾空白并转小写。 */
export const canonicalModelId = (model: string) => model.trim().toLowerCase();

/** 清洗旧配置里的节点值；去重保证 HTML 列表键与添加下拉一致。 */
export function normalizeNodes(values: readonly string[]): DispatchNode[] {
  const result: DispatchNode[] = [];
  for (const value of values) {
    const node = value.trim().toLowerCase();
    if (VALID_NODES.has(node) && !result.includes(node as DispatchNode)) result.push(node as DispatchNode);
  }
  return result;
}

/** 全局链的展示值：兼容旧 smart/priority/fallback 配置。 */
export function globalNodes(policy: DispatchPolicy): DispatchNode[] {
  const mapped = policy.nodes != null
    ? policy.nodes
    : policy.strategy === 'priority' ? policy.priority : ['auto'];
  const nodes = normalizeNodes(mapped);
  return policy.fallback ? nodes : nodes.slice(0, 1);
}

/** 模型链的展示值；空数组合法，且不等同于“未绑定”。 */
export function modelNodes(policy: DispatchPolicy, model: string): DispatchNode[] {
  const chain = policy.per_model[canonicalModelId(model)];
  if (chain == null) return globalNodes(policy);
  const nodes = normalizeNodes(chain);
  return policy.fallback ? nodes : nodes.slice(0, 1);
}

/** 保存全局链：保留所有隐藏旧字段，并解除旧 fallback=false 的截断。 */
export function withGlobalNodes(policy: DispatchPolicy, nodes: readonly string[]): DispatchPolicy {
  return { ...policy, nodes: normalizeNodes(nodes), fallback: true };
}

/** 保存模型链：保留全局链与其它模型链；空链仍写入，表示 [auto]。 */
export function withModelNodes(
  policy: DispatchPolicy,
  model: string,
  nodes: readonly string[],
): DispatchPolicy {
  return {
    ...policy,
    fallback: true,
    per_model: { ...policy.per_model, [canonicalModelId(model)]: normalizeNodes(nodes) },
  };
}

export function withoutModelNodes(policy: DispatchPolicy, model: string): DispatchPolicy {
  const perModel = { ...policy.per_model };
  delete perModel[canonicalModelId(model)];
  return { ...policy, fallback: true, per_model: perModel };
}

export function availableNodes(nodes: readonly DispatchNode[]): DispatchNode[] {
  return DISPATCH_NODE_KEYS.filter((node) => !nodes.includes(node));
}

/** 数组内移动；越界或原位移动返回原数组。 */
export function moveNode(nodes: readonly DispatchNode[], from: number, to: number): DispatchNode[] {
  if (from === to || from < 0 || to < 0 || from >= nodes.length || to >= nodes.length) return [...nodes];
  const next = [...nodes];
  const [node] = next.splice(from, 1);
  next.splice(to, 0, node);
  return next;
}

/** 拖拽落下：dragged 落在 target 的上半（after=false）插到其前，下半插到其后 */
export function dropNode(nodes: readonly DispatchNode[], dragged: DispatchNode, target: DispatchNode, after: boolean): DispatchNode[] {
  const from = nodes.indexOf(dragged);
  const t = nodes.indexOf(target);
  if (from < 0 || t < 0 || from === t) return [...nodes];
  let to = t + (after ? 1 : 0);
  if (from < to) to -= 1;
  return moveNode(nodes, from, to);
}

export function addNode(nodes: readonly DispatchNode[], node: DispatchNode): DispatchNode[] {
  return nodes.includes(node) ? [...nodes] : [...nodes, node];
}

export function removeNode(nodes: readonly DispatchNode[], index: number): DispatchNode[] {
  return index < 0 || index >= nodes.length ? [...nodes] : nodes.filter((_, i) => i !== index);
}
