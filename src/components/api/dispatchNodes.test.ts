import { describe, expect, it } from 'vitest';

import type { DispatchNode, DispatchPolicy } from '../../types';
import {
  addNode,
  availableNodes,
  canonicalModelId,
  dropNode,
  globalNodes,
  modelNodes,
  moveNode,
  normalizeNodes,
  removeNode,
  withGlobalNodes,
  withModelNodes,
  withoutModelNodes,
} from './dispatchNodes';

const policy = (patch: Partial<DispatchPolicy> = {}): DispatchPolicy => ({
  strategy: 'smart',
  priority: ['buddy', 'trae', 'qoder', 'codearts', 'buddy-ai', 'custom'],
  per_model: {},
  fallback: true,
  model_source_labels: true,
  reserve_credits: 50,
  updated_at: 7,
  ...patch,
});

describe('dispatchNodes（nodes 链纯函数）', () => {
  it('清洗非法值、转小写、去除首尾空白并去重', () => {
    expect(normalizeNodes([' Trae ', 'auto', 'bogus', 'trae', ' CUSTOM ', ' DUMATE '])).toEqual(['trae', 'auto', 'custom', 'dumate']);
  });

  it('旧配置映射：smart → [auto]；priority → priority；fallback=false 仅首节点', () => {
    expect(globalNodes(policy())).toEqual(['auto']);
    expect(globalNodes(policy({ strategy: 'priority' }))).toEqual(['buddy', 'trae', 'qoder', 'codearts', 'buddy-ai', 'custom']);
    expect(globalNodes(policy({ nodes: ['qoder', 'auto'], strategy: 'priority' }))).toEqual(['qoder', 'auto']);
    expect(globalNodes(policy({ nodes: ['qoder', 'auto'], fallback: false }))).toEqual(['qoder']);
  });

  it('保存全局链保留隐藏字段并解除 fallback=false 截断', () => {
    const before = policy({ nodes: ['trae'], fallback: false });
    const next = withGlobalNodes(before, ['qoder', 'trae', 'qoder']);
    expect(next.nodes).toEqual(['qoder', 'trae']);
    expect(next.fallback).toBe(true);
    expect(next.priority).toBe(before.priority);
    expect(next.strategy).toBe('smart');
    expect(next.per_model).toBe(before.per_model);
    expect(next.reserve_credits).toBe(50);
    expect(next.model_source_labels).toBe(true);
    expect(before.nodes).toEqual(['trae']);
  });

  it('模型链 canonical 化、空链保留、删除不影响其它链', () => {
    const before = policy({ per_model: { 'gpt-4.1': ['trae', 'auto'] } });
    const added = withModelNodes(before, '  GPT-4.1-Mini ', []);
    expect(added.per_model['gpt-4.1-mini']).toEqual([]);
    expect(added.per_model['gpt-4.1']).toEqual(['trae', 'auto']);
    expect(added.fallback).toBe(true);
    expect(added.priority).toBe(before.priority);
    expect(modelNodes(added, 'GPT-4.1-Mini')).toEqual([]);
    expect(modelNodes(added, '未绑定模型')).toEqual(globalNodes(added));
    expect(withGlobalNodes(before, [])).toMatchObject({ nodes: [], fallback: true });
    const removed = withoutModelNodes(added, ' GPT-4.1-Mini');
    expect(removed.per_model['gpt-4.1-mini']).toBeUndefined();
    expect(removed.per_model['gpt-4.1']).toEqual(['trae', 'auto']);
    expect(canonicalModelId(' A B ')).toBe('a b');
  });

  it('未绑定模型沿用全局链，显式空模型链仍等同 auto，per_model 链规范化与去重', () => {
    const global = policy({ nodes: ['trae', 'auto'] });
    expect(modelNodes(global, 'gpt-unbound')).toEqual(['trae', 'auto']);
    expect(modelNodes({ ...global, per_model: { 'gpt-empty': [] } }, 'gpt-empty')).toEqual([]);
    expect(globalNodes({ ...global, per_model: { 'gpt-empty': [] } })).toEqual(['trae', 'auto']);
    const rawPerModel = policy({ per_model: { 'gpt-raw': [' Trae ', 'auto', 'trae', 'invalid'] as unknown as DispatchNode[] } });
    expect(modelNodes(rawPerModel, 'gpt-raw')).toEqual(['trae', 'auto']);
  });

  it('移动/添加/删除不修改原数组，越界安全', () => {
    const nodes = ['trae', 'auto', 'qoder'] as const;
    expect(moveNode(nodes, 0, 2)).toEqual(['auto', 'qoder', 'trae']);
    expect(moveNode(nodes, 2, 0)).toEqual(['qoder', 'trae', 'auto']);
    expect(moveNode(nodes, 1, 1)).toEqual([...nodes]);
    expect(moveNode(nodes, -1, 2)).toEqual([...nodes]);
    expect(moveNode(nodes, 0, 9)).toEqual([...nodes]);
    expect(nodes).toEqual(['trae', 'auto', 'qoder']);
    expect(addNode(nodes, 'buddy')).toEqual(['trae', 'auto', 'qoder', 'buddy']);
    expect(addNode(nodes, 'auto')).toEqual([...nodes]);
    expect(removeNode(nodes, 1)).toEqual(['trae', 'qoder']);
    expect(removeNode(nodes, 8)).toEqual([...nodes]);
    expect(availableNodes(nodes)).toEqual(['buddy', 'buddy-ai', 'codearts', 'custom', 'dumate']);
  });

  it('DuMate 节点：可入链、可保存、不重复添加', () => {
    const before = policy({ nodes: ['trae', 'auto'] });
    const added = withGlobalNodes(before, ['trae', 'dumate', 'auto']);
    expect(added.nodes).toEqual(['trae', 'dumate', 'auto']);
    expect(addNode(['trae', 'auto'] as DispatchNode[], 'dumate')).toEqual(['trae', 'auto', 'dumate']);
    expect(addNode(['dumate', 'trae'] as DispatchNode[], 'dumate')).toEqual(['dumate', 'trae']);
    expect(modelNodes(withModelNodes(before, 'm', ['dumate', 'auto']), 'm')).toEqual(['dumate', 'auto']);
  });

  it('dropNode 上半插前、下半插后，与拖拽指示线一致', () => {
    const chain: DispatchNode[] = ['trae', 'buddy', 'qoder', 'auto'];
    expect(dropNode(chain, 'qoder', 'trae', false)).toEqual(['qoder', 'trae', 'buddy', 'auto']);
    expect(dropNode(chain, 'qoder', 'trae', true)).toEqual(['trae', 'qoder', 'buddy', 'auto']);
    expect(dropNode(chain, 'trae', 'auto', true)).toEqual(['buddy', 'qoder', 'auto', 'trae']);
    expect(dropNode([...chain, 'dumate' as DispatchNode], 'dumate', 'trae', false)).toEqual(['dumate', 'trae', 'buddy', 'qoder', 'auto']);
    expect(dropNode(chain, 'trae', 'buddy', false)).toEqual(chain);
    expect(dropNode(chain, 'trae', 'trae', true)).toEqual(chain);
  });
});
