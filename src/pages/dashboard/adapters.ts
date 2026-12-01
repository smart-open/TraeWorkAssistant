import type {
  CodeartsCreditsSnapshot,
  CodeartsUsageDailyRow,
  CreditsDailySnapshot,
  QoderCheckinRecord,
  QoderCreditsSnapshot,
  UsageHistoryResult,
  WbCheckinRecord,
  WbCreditsSnapshot,
  WbUsageFallback,
  WbUsageOfficialAll,
} from '../../types';

/**
 * 三源视图统一适配层（credits-dashboard-plan.md §4.4）：
 * 各数据命令返回 → BoardPoint[] 的纯函数适配器，可单测。
 * 页内不做静默口径合并——各源覆盖窗口/粒度差异由调用方明示（§8）。
 */

/** 看板统一数据点（date = 本地自然日 YYYY-MM-DD） */
export interface BoardPoint {
  date: string;
  credits?: number;
  tokens?: number;
  calls?: number;
  models: Record<string, { credits?: number; tokens?: number; calls?: number }>;
}

/** Trae 官网消耗明细（usage_history_fetch，日 × 模型，365 天） */
export function traeUsageToPoints(usage: UsageHistoryResult | null): BoardPoint[] {
  if (!usage) return [];
  const byDate = new Map<string, BoardPoint>();
  for (const a of usage.accounts) {
    for (const d of a.daily) {
      const date = d.date.slice(0, 10);
      let p = byDate.get(date);
      if (!p) {
        p = { date, models: {} };
        byDate.set(date, p);
      }
      p.credits = (p.credits ?? 0) + d.credits;
      p.calls = (p.calls ?? 0) + d.sessions;
      for (const [model, credits] of Object.entries(d.models)) {
        const m = (p.models[model] ??= {});
        m.credits = (m.credits ?? 0) + credits;
      }
    }
  }
  return [...byDate.values()].sort((x, y) => x.date.localeCompare(y.date));
}

/** Buddy 官网用量聚合（workbuddy_usage_official_all，日合计，31 天零填充） */
export function wbOfficialAllToPoints(r: WbUsageOfficialAll | null): BoardPoint[] {
  // 冷启动无账号凭证时后端返回 {status:'empty'} 空态（无 daily 字段；类型别名按 main
  // 口径未建模联合），判空防 TypeError（issue #72 整页崩溃）
  if (!r || !r.daily) return [];
  return r.daily.map((d) => ({ date: d.date.slice(0, 10), credits: d.usage, models: {} }));
}

/**
 * Qoder 本地快照差分（qoder_credits_history，日合计，365 天）。
 * Qoder 官网无按日消耗明细接口，本地快照差分是消耗侧唯一可靠来源；
 * 快照无按模型粒度，models 恒为空（模型排行展示空态）。
 */
export function qoderSnapshotsToPoints(snaps: QoderCreditsSnapshot[]): BoardPoint[] {
  // consumed=null（首日/账号数变动日，差分不可比）不进 points：趋势/热力图留空，
  // 对齐「不可比日不计入」口径与 earned 侧过滤——画 0 会与真实零消耗混淆（审查修复）
  return snaps
    .filter((s) => s.consumed != null)
    .map((s) => ({ date: s.date.slice(0, 10), credits: s.consumed ?? 0, models: {} }));
}

/** Qoder 区间「获得积分」：快照 earned（签到合计口径，与积分统计 Tab 同源） */
export function qoderEarnedByDate(snaps: QoderCreditsSnapshot[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const s of snaps) {
    if (s.earned != null && s.earned > 0) m.set(s.date, (m.get(s.date) ?? 0) + s.earned);
  }
  return m;
}

/** Buddy 快照差分回退（workbuddy_usage_fallback，日合计，365 天快照史） */
export function wbFallbackToPoints(fb: WbUsageFallback | null): BoardPoint[] {
  // 快照不足两天时后端同样返回 {status:'empty'} 空态（无 daily），判空防崩（issue #72）
  if (!fb || !fb.daily) return [];
  return fb.daily.map((d) => ({ date: d.date.slice(0, 10), credits: d.usage, models: {} }));
}

/** Trae 区间「获得积分」：每日快照 earned（积分包 CycleStartTime 归日口径） */
export function traeEarnedByDate(snaps: CreditsDailySnapshot[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const s of snaps) {
    if (s.earned > 0) m.set(s.date, (m.get(s.date) ?? 0) + s.earned);
  }
  return m;
}

/**
 * Trae 区间「获得积分」按账号筛选（issue #82 问题4-1）：用快照 accounts 维度
 * （uid → 当日获得）对 uid 集求和。老快照行无 accounts 明细 → 该日跳过并计数
 * （skippedDates），调用方在 KPI 口径标注中如实说明，不静默混入全局 earned。
 */
export function traeEarnedByDateFiltered(
  snaps: CreditsDailySnapshot[],
  uids: Set<string>,
): { byDate: Map<string, number>; skippedDates: number } {
  const byDate = new Map<string, number>();
  let skippedDates = 0;
  for (const s of snaps) {
    const acc = s.accounts;
    if (!acc || Object.keys(acc).length === 0) {
      if (s.earned > 0) skippedDates++;
      continue;
    }
    let sum = 0;
    for (const uid of uids) sum += acc[uid] ?? 0;
    if (sum > 0) byDate.set(s.date, (byDate.get(s.date) ?? 0) + sum);
  }
  return { byDate, skippedDates };
}

/** Buddy 区间「获得积分」：签到日志 reward 聚合（§2.2 方案 A 口径，仅含签到新增） */
export function wbCheckinEarnedByDate(recs: WbCheckinRecord[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const r of recs) {
    const reward = r.reward ?? 0;
    if (reward > 0) m.set(r.date, (m.get(r.date) ?? 0) + reward);
  }
  return m;
}

/**
 * Buddy 区间「获得积分」（§2.2 方案 B 优先口径）：快照 earned（余额差分 + 签到归并）。
 * earned 为 null/缺省（老快照行/未统计）的日期不出现在结果中，由调用方回退方案 A。
 */
export function wbSnapshotEarnedByDate(snaps: WbCreditsSnapshot[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const s of snaps) {
    if (s.earned != null && s.earned > 0) m.set(s.date, (m.get(s.date) ?? 0) + s.earned);
  }
  return m;
}

/** 两张 earned 映射归并：优先取 b（快照口径），缺失日期回落 a（签到口径） */
export function mergeEarned(
  fallback: Map<string, number>,
  preferred: Map<string, number>,
): Map<string, number> {
  const m = new Map<string, number>();
  for (const [d, v] of fallback) m.set(d, v);
  for (const [d, v] of preferred) m.set(d, v);
  return m;
}

/**
 * Buddy 区间「获得积分」按账号筛选（issue #82 问题4-1）：
 * 快照全局 earned 无账号维度不可拆，改为前端逐账号推导——
 * 相邻快照对 uid 集取 balance 正向差分（沿用后端「uid 集在两侧快照不完整/余额缺失
 * 不采信差分」守卫语义），可比日取 max(差分, uid 集签到 reward 合计)（同后端归并），
 * 不可比日回退 uid 集签到口径。
 */
export function wbEarnedByDateFiltered(
  snaps: WbCreditsSnapshot[],
  recs: WbCheckinRecord[],
  uids: Set<string>,
): Map<string, number> {
  const checkinByDate = wbCheckinEarnedByDate(recs.filter((r) => uids.has(r.user_id)));
  const sorted = [...snaps].sort((a, b) => a.date.localeCompare(b.date));
  const balanceOf = (s: WbCreditsSnapshot, uid: string): number | null | undefined => {
    const hit = s.accounts.find((a) => a.user_id === uid);
    return hit ? hit.balance : undefined;
  };
  const m = new Map<string, number>();
  for (let i = 1; i < sorted.length; i++) {
    const prev = sorted[i - 1];
    const cur = sorted[i];
    let diff = 0;
    let comparable = true;
    for (const uid of uids) {
      const p = balanceOf(prev, uid);
      const c = balanceOf(cur, uid);
      if (p == null || c == null) {
        comparable = false;
        break;
      }
      diff += c - p;
    }
    if (!comparable) continue;
    const day = cur.date.slice(0, 10);
    const chk = checkinByDate.get(day) ?? 0;
    const earned = Math.max(diff > 0 ? diff : 0, chk);
    if (earned > 0) m.set(day, (m.get(day) ?? 0) + earned);
  }
  // 首日/无前置快照的日期：差分不可得，回退签到口径
  for (const [d, v] of checkinByDate) {
    if (!m.has(d)) m.set(d, v);
  }
  return m;
}

/**
 * Qoder 区间「获得积分」按账号筛选（issue #82 问题4-1）：
 * 快照 earned 全账号合并不可拆，但其源头 = 逐账号签到 reward 合计
 * （tasks/qoder_credits.rs checkin_recharge_today 按 reward 求和）→
 * 直接过滤 qoderCheckin 的 uid 集求 reward，与全局快照同源口径。
 */
export function qoderEarnedByDateFiltered(
  recs: QoderCheckinRecord[],
  uids: Set<string>,
): Map<string, number> {
  const m = new Map<string, number>();
  for (const r of recs) {
    if (!uids.has(r.user_id)) continue;
    const reward = r.reward ?? 0;
    if (reward > 0) m.set(r.date, (m.get(r.date) ?? 0) + reward);
  }
  return m;
}

/**
 * CodeArts 本地快照差分（codearts_credits_history，日合计，365 天）。
 * CodeArts 官方「套餐与用量」页仅含余额口径、无按日消耗明细 → 本地快照差分是
 * 消耗侧唯一来源；快照无按模型粒度，models 恒为空（模型排行展示空态）。
 * consumed=null（首日/账号数变动日）不进 points，对齐 Qoder「不可比日不计入」口径。
 */
export function codeartsSnapshotsToPoints(snaps: CodeartsCreditsSnapshot[]): BoardPoint[] {
  return snaps
    .filter((s) => s.consumed != null)
    .map((s) => ({ date: s.date.slice(0, 10), credits: s.consumed ?? 0, models: {} }));
}

/**
 * CodeArts 官网每日用量 → BoardPoint[]（官方源；天×账号×模型明细聚合为日×模型）。
 * 数据链路：codearts_usage_daily_query 落库行（pt/ct/tokens/credits/model）→ 日粒度合并。
 * 消耗积分与 Token 同源共用：credits=Σcredits、tokens=Σtokens、calls=Σ(pt>0|ct>0 行数近似)；
 * 模型明细同时携带 credits/tokens（积分统计与 Token 统计各取所需）。
 */
export function codeartsUsageDailyToPoints(rows: CodeartsUsageDailyRow[] | null): BoardPoint[] {
  if (!rows) return [];
  const byDate = new Map<string, BoardPoint>();
  for (const r of rows) {
    const date = r.date.slice(0, 10);
    let p = byDate.get(date);
    if (!p) {
      p = { date, models: {} };
      byDate.set(date, p);
    }
    p.credits = (p.credits ?? 0) + (r.credits ?? 0);
    p.tokens = (p.tokens ?? 0) + (r.tokens ?? 0);
    if ((r.pt ?? 0) > 0 || (r.ct ?? 0) > 0) p.calls = (p.calls ?? 0) + 1;
    const m = (p.models[r.model] ??= {});
    m.credits = (m.credits ?? 0) + (r.credits ?? 0);
    m.tokens = (m.tokens ?? 0) + (r.tokens ?? 0);
  }
  return [...byDate.values()].sort((a, b) => a.date.localeCompare(b.date));
}

/**
 * CodeArts 区间「获得积分」：快照 earned 合计（当日签到奖励合计，无签到记录日为 0）。
 * CodeArts 有每日签到（最高 1000 积分/日），earned 来自签到逐笔领取落库行按日合计；
 * 快照缺 earned 字段的老行跳过。
 */
export function codeartsEarnedByDate(snaps: CodeartsCreditsSnapshot[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const s of snaps) {
    if (s.earned != null && s.earned > 0) m.set(s.date, (m.get(s.date) ?? 0) + s.earned);
  }
  return m;
}

/**
 * CodeArts 区间「获得积分」按账号筛选（issue #82 问题4-1 同款）：
 * 快照 accounts 维度仅含 uid → 当前余额/套餐拆分（types.ts accounts 语义），
 * 无「按账号当日获得」字段——筛选态无逐账号获得明细可落，如实返回空 Map
 * （趋势图「获得」线留空），绝不回退用余额冒充获得量（否则曲线变成恒定
 * 高位余额直线，数值虚高失真）。无筛选口径时由调用方改用签到流水求和。
 */
export function codeartsEarnedByDateFiltered(
  snaps: CodeartsCreditsSnapshot[],
  uids: Set<string>,
): Map<string, number> {
  void snaps;
  void uids;
  return new Map<string, number>();
}
