import { describe, expect, it } from 'vitest';

import { fmtModelName, fmtRemaining, fmtUntilLabel, healthBadgePlan } from './PoolHealthBadges';
import type { PoolStatus } from '../../types';

/** 本地时间 2026-11-02 12:00:00（避免断言绑死 UTC 偏移） */
const NOW = Math.floor(new Date(2026, 10, 2, 12, 0, 0).getTime() / 1000);

/** 最小池状态（仅单测所需字段；默认健康账号） */
const state = (over: Partial<PoolStatus> = {}) =>
  ({
    uid: 'uid_a',
    name: 'A',
    credits: 100,
    credits_expire_at: null,
    cooling: false,
    cooldown_until: null,
    cooldown_reason: null,
    disabled: false,
    err_count: 0,
    inflight: 0,
    ...over,
  }) as PoolStatus;

/** 429 账号×模型冷却条目（剩余秒由 until 推导） */
const modelCd = (model: string, until: number) => ({
  model,
  until,
  kind: 'SoftRate',
  remaining_s: until - NOW,
});

describe('healthBadgePlan 展示优先级', () => {
  it('单模型限流：徽标显示模型名 + 恢复时刻', () => {
    const p = healthBadgePlan(
      state({ account_model_cooldowns: [modelCd('glm-5', NOW + 120)] }),
      NOW,
      true,
    );
    expect(p.model?.text).toBe('限流 glm-5 · 至 12:02');
    expect(p.model?.title).toBe('glm-5 · 至 12:02（剩 2m）');
    expect(p.showReady).toBe(false);
  });

  it('disabled：模型徽标不出现（账号级优先）', () => {
    const p = healthBadgePlan(
      state({ disabled: true, account_model_cooldowns: [modelCd('glm-5', NOW + 120)] }),
      NOW,
      true,
    );
    expect(p.showDisabled).toBe(true);
    expect(p.model).toBeNull();
  });

  it('hard_credit：模型明细只作为账号级徽标的 hover', () => {
    const p = healthBadgePlan(
      state({ hard_credit: true, account_model_cooldowns: [modelCd('glm-5', NOW + 120)] }),
      NOW,
      true,
    );
    expect(p.showHardCredit).toBe(true);
    expect(p.model).toBeNull();
    expect(p.modelDetailTitle).toBe('glm-5 · 至 12:02（剩 2m）');
  });

  it('账号级 cooling：模型明细进 hover，且不显示就绪/在途', () => {
    const p = healthBadgePlan(
      state({
        cooling: true,
        cooldown_reason: 'SoftRate',
        inflight: 2,
        account_model_cooldowns: [modelCd('glm-5', NOW + 60)],
      }),
      NOW,
      true,
    );
    expect(p.showCooling).toBe(true);
    expect(p.model).toBeNull();
    expect(p.modelDetailTitle).toBe('glm-5 · 至 12:01（剩 1m）');
    expect(p.showReady).toBe(false);
    expect(p.showInflight).toBe(false);
  });

  it('过期模型冷却不计入徽标，账号回到就绪', () => {
    const p = healthBadgePlan(
      state({ account_model_cooldowns: [modelCd('glm-5', NOW - 1)] }),
      NOW,
      true,
    );
    expect(p.model).toBeNull();
    expect(p.showReady).toBe(true);
  });

  it('多模型限流：主徽标收成计数，hover 逐行列明细', () => {
    const p = healthBadgePlan(
      state({
        account_model_cooldowns: [modelCd('b-model', NOW + 300), modelCd('a-model', NOW + 60)],
      }),
      NOW,
      true,
    );
    expect(p.model?.text).toBe('限流 2 个模型');
    expect(p.model?.title.split('\n')).toEqual([
      'a-model · 至 12:01（剩 1m）',
      'b-model · 至 12:05（剩 5m）',
    ]);
    expect(p.model?.text).not.toContain('a-model');
  });

  it('服务未运行：不显示就绪/在途，但冷却类徽标仍可见', () => {
    const p = healthBadgePlan(
      state({ inflight: 1, account_model_cooldowns: [modelCd('glm-5', NOW + 60)] }),
      NOW,
      false,
    );
    expect(p.showReady).toBe(false);
    expect(p.showInflight).toBe(false);
    expect(p.model?.text).toContain('glm-5');
  });

  it('账号级 cooling 带 until：徽标后缀带剩余秒数（issue #305）', () => {
    const p = healthBadgePlan(
      state({ cooling: true, cooldown_reason: 'SoftRate', cooldown_until: NOW + 90 }),
      NOW,
      true,
    );
    expect(p.showCooling).toBe(true);
    expect(p.coolingSuffix).toBe(' · 1m');
  });

  it('cooling 无 until / 已过期：后缀为空（旧后端兼容）', () => {
    const p1 = healthBadgePlan(
      state({ cooling: true, cooldown_reason: 'SoftRate' }),
      NOW,
      true,
    );
    expect(p1.coolingSuffix).toBe('');
    const p2 = healthBadgePlan(
      state({ cooling: true, cooldown_reason: 'SoftRate', cooldown_until: NOW - 5 }),
      NOW,
      true,
    );
    expect(p2.coolingSuffix).toBe('');
  });

  it('fmtUntilLabel：当天只给 HH:MM，跨天补 MM-DD', () => {
    expect(fmtUntilLabel(NOW + 125, NOW)).toBe('12:02');
    const tomorrow = Math.floor(new Date(2026, 10, 3, 1, 5, 0).getTime() / 1000);
    expect(fmtUntilLabel(tomorrow, NOW)).toBe('11-03 01:05');
  });

  it('fmtRemaining 紧凑格式', () => {
    expect(fmtRemaining(0)).toBe('0s');
    expect(fmtRemaining(42)).toBe('42s');
    expect(fmtRemaining(42 * 60)).toBe('42m');
    expect(fmtRemaining(14 * 3600 + 40 * 60)).toBe('14h40m');
  });

  it('fmtModelName：异常长模型名截断展示（全名保留在 hover title）', () => {
    // 恰好 24 字符不截断
    expect(fmtModelName('x'.repeat(24))).toBe('x'.repeat(24));
    // 25 字符截断为 24 + 省略号
    expect(fmtModelName('x'.repeat(25))).toBe(`${'x'.repeat(24)}…`);
    // 正常短名原样
    expect(fmtModelName('glm-5')).toBe('glm-5');
  });
});
