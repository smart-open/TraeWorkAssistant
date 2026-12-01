import { describe, expect, it } from 'vitest';

import type { ApiPoolFile } from '../../types';
import { DISPATCH_PRESETS, matchPreset } from './dispatchPresets';

describe('matchPreset（调度策略收口：预设匹配）', () => {
  it('数据未就绪（pool/policy 为 null）返回 undefined', () => {
    expect(matchPreset(null, { strategy: 'smart' })).toBeUndefined();
    expect(
      matchPreset(
        { strategy: '', wb_strategy: '', qoder_strategy: '', buddy_ai_strategy: '', codearts_strategy: '' },
        null,
      ),
    ).toBeUndefined();
    expect(matchPreset(null, null)).toBeUndefined();
  });

  it('默认配置（Buddy 空 = 公平轮转 WB 专属默认）不命中预设（自定义组合）', () => {
    // Buddy 池空语义改为 fair_rotation（PR #187，与后端 resolve_wb 对齐），
    // 而预设池内策略均为显式值 → api_pool.json 全空默认不再命中「积分保鲜」；
    // 命中 fresh 需 Buddy 显式配 expire_first。
    // api_pool.json 默认全空串：trae/qoder/buddyAi/codearts 跟随 expire_first，
    // Buddy 池空串 = fair_rotation（WB 专属默认）→ 无预设命中
    expect(
      matchPreset(
        { strategy: '', wb_strategy: '', qoder_strategy: '', buddy_ai_strategy: '', codearts_strategy: '' },
        { strategy: 'smart' },
      )?.key,
    ).toBeUndefined();
    const hit = matchPreset(
      {
        strategy: '',
        wb_strategy: 'expire_first',
        qoder_strategy: '',
        buddy_ai_strategy: '',
        codearts_strategy: '',
      },
      { strategy: 'smart' },
    );
    expect(hit?.key).toBe('fresh');
  });

  it('显式 expire_first 各池 + 智能调度命中「积分保鲜」', () => {
    const hit = matchPreset(
      {
        strategy: 'expire_first',
        wb_strategy: 'expire_first',
        qoder_strategy: 'expire_first',
        buddy_ai_strategy: 'expire_first',
        codearts_strategy: 'expire_first',
      },
      { strategy: 'smart' },
    );
    expect(hit?.key).toBe('fresh');
  });

  it('Qoder/BuddyAI/CodeArts 池空串跟随 Trae 池生效值（跟随 weighted 命中「智能均衡」）', () => {
    const hit = matchPreset(
      { strategy: 'weighted', wb_strategy: 'weighted', qoder_strategy: '', buddy_ai_strategy: '', codearts_strategy: '' },
      { strategy: 'smart' },
    );
    expect(hit?.key).toBe('balanced');
    expect(hit?.recommended).toBe(true);
    // Buddy 池空串 = 公平轮转默认（不再跟随 Trae 池）→ 不命中任何预设
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: '', qoder_strategy: '', buddy_ai_strategy: '', codearts_strategy: '' },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    // 与上一用例互为独立变体：Trae 基准改为 expire_first，
    // Buddy 空串不跟随（fair_rotation）必须显式 expire_first 才能命中
    const fresh = matchPreset(
      { strategy: 'expire_first', wb_strategy: 'expire_first', qoder_strategy: '', buddy_ai_strategy: '', codearts_strategy: '' },
      { strategy: 'smart' },
    );
    expect(fresh?.key).toBe('fresh');
    // Buddy 缺显式对齐时 fair_rotation 不等于 expire_first → 不命中
    expect(
      matchPreset(
        { strategy: 'expire_first', wb_strategy: '', qoder_strategy: '', buddy_ai_strategy: '', codearts_strategy: '' },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
  });

  it('固定优先级组合命中「固定优先」', () => {
    const hit = matchPreset(
      {
        strategy: 'expire_first',
        wb_strategy: 'expire_first',
        qoder_strategy: 'expire_first',
        buddy_ai_strategy: 'expire_first',
        codearts_strategy: 'expire_first',
      },
      { strategy: 'priority' },
    );
    expect(hit?.key).toBe('fixed');
  });

  it('非预设组合（如 Trae/Buddy 策略不同）返回 undefined（自定义组合）', () => {
    expect(
      matchPreset(
        {
          strategy: 'weighted',
          wb_strategy: 'p2c',
          qoder_strategy: 'weighted',
          buddy_ai_strategy: 'weighted',
          codearts_strategy: 'weighted',
        },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    expect(
      matchPreset(
        {
          strategy: 'random',
          wb_strategy: 'random',
          qoder_strategy: 'random',
          buddy_ai_strategy: 'random',
          codearts_strategy: 'random',
        },
        { strategy: 'priority' },
      ),
    ).toBeUndefined();
  });

  it('池间策略一致但池内策略不匹配时不命中', () => {
    expect(
      matchPreset(
        {
          strategy: 'random',
          wb_strategy: 'random',
          qoder_strategy: 'random',
          buddy_ai_strategy: 'random',
          codearts_strategy: 'random',
        },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
  });

  it('Qoder 池内策略纳入匹配（qoder_strategy 可配）：偏离预设即自定义组合', () => {
    // 各池中仅 Qoder 独立配了 p2c（其余 weighted）→ 不再命中「智能均衡」
    expect(
      matchPreset(
        {
          strategy: 'weighted',
          wb_strategy: 'weighted',
          qoder_strategy: 'p2c',
          buddy_ai_strategy: 'weighted',
          codearts_strategy: 'weighted',
        },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    // 各池全部 p2c → 命中「低延迟优先」
    expect(
      matchPreset(
        { strategy: 'p2c', wb_strategy: 'p2c', qoder_strategy: 'p2c', buddy_ai_strategy: 'p2c', codearts_strategy: 'p2c' },
        { strategy: 'smart' },
      )?.key,
    ).toBe('fast');
    // qoder_strategy 显式独立配 weighted，其余空（Buddy=fair_rotation、BuddyAI/CodeArts 跟随 weighted）→ 自定义组合
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: '', qoder_strategy: 'weighted', buddy_ai_strategy: '', codearts_strategy: '' },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    // qoder_strategy 显式独立配 weighted，Buddy 显式 weighted（其余空跟随）→ 命中「智能均衡」
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: 'weighted', qoder_strategy: 'weighted', buddy_ai_strategy: '', codearts_strategy: '' },
        { strategy: 'smart' },
      )?.key,
    ).toBe('balanced');
  });

  it('BuddyAI 国际池内策略纳入匹配（buddy_ai_strategy 可配）：偏离预设即自定义组合', () => {
    // 各池中仅 BuddyAI 国际池独立配了 credit_first（其余 weighted）→ 不再命中「智能均衡」
    expect(
      matchPreset(
        {
          strategy: 'weighted',
          wb_strategy: 'weighted',
          qoder_strategy: 'weighted',
          buddy_ai_strategy: 'credit_first',
          codearts_strategy: 'weighted',
        },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    // BuddyAI 独立配 weighted，Buddy 空串（fair_rotation）→ 自定义组合（Buddy 不再跟随 Trae）
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: '', qoder_strategy: '', buddy_ai_strategy: 'weighted', codearts_strategy: '' },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    // buddy_ai_strategy 显式独立配 weighted，Buddy/Qoder 显式 weighted → 命中「智能均衡」
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: 'weighted', qoder_strategy: 'weighted', buddy_ai_strategy: 'weighted', codearts_strategy: 'weighted' },
        { strategy: 'smart' },
      )?.key,
    ).toBe('balanced');
  });

  it('CodeArts 池内策略纳入匹配（codearts_strategy 可配）：偏离预设即自定义组合', () => {
    // 各池中仅 CodeArts 池独立配了 credit_first（其余 weighted）→ 不再命中「智能均衡」
    expect(
      matchPreset(
        {
          strategy: 'weighted',
          wb_strategy: 'weighted',
          qoder_strategy: 'weighted',
          buddy_ai_strategy: 'weighted',
          codearts_strategy: 'credit_first',
        },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
    // codearts_strategy 空串跟随 Trae 池生效值（weighted）→ 命中「智能均衡」
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: 'weighted', qoder_strategy: 'weighted', buddy_ai_strategy: 'weighted', codearts_strategy: '' },
        { strategy: 'smart' },
      )?.key,
    ).toBe('balanced');
    // CodeArts 独立配 p2c（其余 weighted）→ 自定义组合
    expect(
      matchPreset(
        { strategy: 'weighted', wb_strategy: 'weighted', qoder_strategy: 'weighted', buddy_ai_strategy: 'weighted', codearts_strategy: 'p2c' },
        { strategy: 'smart' },
      ),
    ).toBeUndefined();
  });

  it('预设定义完整：5 组且互不重复、均含名称与说明与五池策略', () => {
    expect(DISPATCH_PRESETS).toHaveLength(5);
    const keys = new Set(DISPATCH_PRESETS.map((p) => p.key));
    expect(keys.size).toBe(5);
    for (const p of DISPATCH_PRESETS) {
      expect(p.name).toBeTruthy();
      expect(p.desc).toBeTruthy();
      expect(['smart', 'priority']).toContain(p.inter);
      // 每组预设的池内策略五池齐备且为合法取值（与后端 PoolStrategy::parse 对齐）
      for (const s of [p.trae, p.buddy, p.qoder, p.buddyAi, p.codearts]) {
        expect([
          'expire_first',
          'credit_first',
          'random',
          'weighted',
          'p2c',
          'fair_rotation',
        ]).toContain(s);
      }
    }
  });
});
