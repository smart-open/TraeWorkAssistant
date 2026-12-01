/**
 * 调度策略中心 · 最佳组合预设与匹配逻辑（纯函数，便于单测）
 * 从 ResourceSummary.tsx 抽出：预设定义 + 当前配置 → 预设命中判定。
 * 匹配规则：池间策略一致 + Trae 池策略一致（空串语义等同 expire_first 默认）
 * + Buddy(WorkBuddy) 池策略一致（**空 = 加权公平轮转 fair_rotation，WB 专属
 * 默认 PR #187，2026-11 起**——与后端 PoolStrategy::resolve_wb 同口径）+
 * Qoder 池策略一致（空 = 跟随 Trae 池生效值）+ BuddyAI 国际池策略一致
 *（空 = 跟随 Trae 池生效值，同 Qoder 语义）+ CodeArts 池策略一致
 *（空 = 跟随 Trae 池生效值，与 Qoder 同语义）。
 * 注意：Qoder 池与 Trae / Buddy 同等地位参与池间策略调度（默认优先级序位于
 * 尾部，可在「固定优先级」中上移，smart 重排同样覆盖 Qoder）；BuddyAI 国际池
 * 已参与池间候选序（后端 resolve_target 对缺失池自动补尾）；CodeArts 池默认
 * 优先级即在列（默认序第 4 位）；池内策略已纳入匹配（qoder_strategy /
 * buddy_ai_strategy / codearts_strategy 可配）。
 */
import type { ApiPoolFile, DispatchPolicy } from '../../types';

/** 最佳组合预设：inter = 池间策略；trae / buddy / qoder / buddyAi / codearts = 各池池内策略（预设均为显式策略） */
export interface DispatchPreset {
  key: string;
  name: string;
  desc: string;
  inter: DispatchPolicy['strategy'];
  trae: string;
  buddy: string;
  qoder: string;
  buddyAi: string;
  codearts: string;
  recommended?: boolean;
}

export const DISPATCH_PRESETS: DispatchPreset[] = [
  {
    key: 'balanced',
    name: '智能均衡',
    desc: '池间智能排序 + 各池三因子加权随机：负载均匀防热点，兼顾到期 / 倍率 / 积分',
    inter: 'smart',
    trae: 'weighted',
    buddy: 'weighted',
    qoder: 'weighted',
    buddyAi: 'weighted',
    codearts: 'weighted',
    recommended: true,
  },
  {
    key: 'fresh',
    name: '积分保鲜',
    desc: '各池均优先服务积分先到期的账号：集中消耗临期积分包直至该账号耗尽后自动切换，非均匀轮换，减少浪费',
    inter: 'smart',
    trae: 'expire_first',
    buddy: 'expire_first',
    qoder: 'expire_first',
    buddyAi: 'expire_first',
    codearts: 'expire_first',
  },
  {
    key: 'even',
    name: '均匀摊销',
    desc: '各池均优先服务余额最多的账号：积分消耗曲线平滑，余额齐头并进',
    inter: 'smart',
    trae: 'credit_first',
    buddy: 'credit_first',
    qoder: 'credit_first',
    buddyAi: 'credit_first',
    codearts: 'credit_first',
  },
  {
    key: 'fast',
    name: '低延迟优先',
    desc: '各池 P2C 随机二选一：两次采样择优，天然避开冷却 / 慢账号，请求更快',
    inter: 'smart',
    trae: 'p2c',
    buddy: 'p2c',
    qoder: 'p2c',
    buddyAi: 'p2c',
    codearts: 'p2c',
  },
  {
    key: 'fixed',
    name: '固定优先',
    desc: '多源模型固定池优先级（可在下方调整顺序，Qoder 默认序尾部、可上移），池内积分先过期优先',
    inter: 'priority',
    trae: 'expire_first',
    buddy: 'expire_first',
    qoder: 'expire_first',
    buddyAi: 'expire_first',
    codearts: 'expire_first',
  },
];

/** 当前配置命中的预设；无命中（自定义组合）或数据未就绪时返回 undefined */
export function matchPreset(
  pool: Pick<
    ApiPoolFile,
    'strategy' | 'wb_strategy' | 'qoder_strategy' | 'buddy_ai_strategy' | 'codearts_strategy'
  > | null,
  policy: Pick<DispatchPolicy, 'strategy'> | null,
): DispatchPreset | undefined {
  if (!pool || !policy) return undefined;
  const trae = pool.strategy || 'expire_first';
  // Buddy 池空值默认 = 加权公平轮转（与 pool.rs resolve_wb 同口径；PR #187 起
  // 不再跟随 Trae 池）——沿用旧「跟随」口径会把 WB 实际跑 fair_rotation 的
  // 配置误判命中「积分保鲜」等预设（2026-11-05 审查 M-2 前端侧）；
  // Qoder / BuddyAI / CodeArts 空串 = 跟随 Trae 池
  //（resolve_qoder / resolve_buddy_ai / resolve_codearts）
  const buddy = pool.wb_strategy || 'fair_rotation';
  const qoder = pool.qoder_strategy || trae;
  const buddyAi = pool.buddy_ai_strategy || trae;
  const codearts = pool.codearts_strategy || trae;
  return DISPATCH_PRESETS.find(
    (p) =>
      policy.strategy === p.inter &&
      trae === p.trae &&
      buddy === p.buddy &&
      qoder === p.qoder &&
      buddyAi === p.buddyAi &&
      codearts === p.codearts,
  );
}
