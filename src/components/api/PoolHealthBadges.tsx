import { useEffect, useState } from 'react';
import { Badge } from '../ui';
import type { PoolStatus } from '../../types';

/**
 * 池账号运行时健康徽标（四池共用：Trae/Buddy/BuddyAI/Qoder）
 *
 * 后端可观测字段：disabled（401/403 禁用）、hard_credit（积分耗尽硬冷却，
 * 次日 04:00 自动恢复探测 F-29 v1.2）、cooling + cooldown_reason（软冷却）、
 * credits / credits_expire_at（零积分 / 积分过期）、inflight（在途并发）、
 * account_model_cooldowns（429 账号×模型冷却）。
 * 可选口径对齐后端 pool::selectable——任一不可选条件命中即不显示「就绪」，
 * 杜绝「界面就绪、实际取不到号」的可观测盲点。
 *
 * B2 审查修复（口径背离）：后端对「积分已过期」仅在快照新鲜（reserve_filter_active
 * ≤24h，src-tauri pool.rs）时才过滤，陈旧/缺失快照 fail-open 实际放行——前端同步
 * 该口径：creditsFetchedAt 非新鲜时不判死，「就绪」按后端实际放行语义显示，杜绝
 * 「界面不就绪、实际取得到号」的反向盲点。零积分过滤后端无新鲜度门槛（c<=0 无条件
 * 排除），前端保持无条件判定。
 */

/** 冷却原因中文映射（ErrKind.as_str 大驼峰 + consecutive_errors / hard_credit 小写蛇形） */
const REASON_LABELS: Record<string, string> = {
  sessiondead: '会话失效(401)',
  forbidden: '禁止访问(403)',
  hardcredit: '积分耗尽',
  hard_credit: '积分耗尽',
  planlimit: '套餐额度用尽',
  softrate: '上游限流(429)',
  notfound: '模型不存在(404)',
  server: '上游服务错误(5xx)',
  client: '上游请求错误(4xx)',
  consecutive_errors: '连续错误熔断',
  refresh_token_invalid: '凭证失效',
};

export function cooldownReasonLabel(reason: string | null | undefined): string {
  if (!reason) return '冷却中';
  return REASON_LABELS[reason.toLowerCase()] ?? reason;
}

/** 剩余秒数 → 紧凑展示（14h40m / 42m / 42s） */
export function fmtRemaining(secs: number): string {
  if (secs <= 0) return '0s';
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  if (h > 0) return `${h}h${m}m`;
  if (m > 0) return `${m}m`;
  return `${secs}s`;
}

/** 模型名展示截断（异常长名撑破 chip 布局；全名保留在 hover title） */
export function fmtModelName(model: string): string {
  return model.length > 24 ? `${model.slice(0, 24)}…` : model;
}

/**
 * 到期时刻 → 本地时间标签：当天只给 `HH:MM`，跨天补 `MM-DD HH:MM`。
 * 徽标直接展示「恢复时刻」而不是倒计时——用户关心的是几点恢复，
 * 剩余秒数放 hover 辅助判断。
 */
export function fmtUntilLabel(until: number, nowSec: number): string {
  const d = new Date(until * 1000);
  const n = new Date(nowSec * 1000);
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const sameDay =
    d.getFullYear() === n.getFullYear() &&
    d.getMonth() === n.getMonth() &&
    d.getDate() === n.getDate();
  if (sameDay) return `${hh}:${mm}`;
  const mo = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${mo}-${day} ${hh}:${mm}`;
}

/** 徽标渲染决策（纯函数，便于单测覆盖展示优先级） */
export interface HealthBadgePlan {
  showDisabled: boolean;
  showHardCredit: boolean;
  showCooling: boolean;
  /** 账号级软冷却倒计时后缀（issue #305，如 ' · 42s'；无 until / 已过期 = ''） */
  coolingSuffix: string;
  /** 模型级限流徽标（账号级状态存在时恒为 null，明细改走 hover） */
  model: { text: string; title: string } | null;
  /** 账号级徽标的 hover 明细（无模型冷却时为 undefined） */
  modelDetailTitle?: string;
  showCreditsExhausted: boolean;
  showCreditsExpired: boolean;
  showInflight: boolean;
  inflight: number;
  showReady: boolean;
}

/**
 * 展示优先级：
 * disabled > hard_credit > 账号级 cooling > 模型级冷却。
 * 同一行同时存在账号级与模型级时只显示账号级，模型明细挂到 hover。
 */
export function healthBadgePlan(
  s: PoolStatus,
  nowSec: number,
  running: boolean,
  tokenInvalid = false,
  creditsFetchedAt: number | null = null,
): HealthBadgePlan {
  const creditsExhausted = s.credits != null && s.credits <= 0;
  const creditsExpired =
    s.credits_expire_at != null && s.credits_expire_at > 0 && s.credits_expire_at < nowSec;
  // 快照新鲜度门槛（对齐 pool.rs reserve_filter_active：非负且 ≤24h 视为新鲜，
  // 缺失/未来时间戳视为陈旧 fail-open）——陈旧快照不判死
  const snapshotFresh =
    creditsFetchedAt != null &&
    creditsFetchedAt <= nowSec &&
    nowSec - creditsFetchedAt <= 24 * 3600;
  const selectable =
    !s.disabled &&
    !s.cooling &&
    !s.hard_credit &&
    !creditsExhausted &&
    !(creditsExpired && snapshotFresh);
  const modelCds = (s.account_model_cooldowns ?? [])
    .filter((c) => c.until > nowSec)
    .sort((a, b) => a.until - b.until);
  const first = modelCds[0];
  // 账号级状态优先：disabled / hard_credit / cooling 任一存在时不展示模型徽标
  const accountLevel = !!s.disabled || !!s.hard_credit || s.cooling;
  // hover 明细：每个模型一行，绝对恢复时刻为主、剩余秒数辅助判断
  const detail = modelCds
    .map(
      (c) =>
        `${c.model} · 至 ${fmtUntilLabel(c.until, nowSec)}（剩 ${fmtRemaining(
          c.remaining_s ?? c.until - nowSec,
        )}）`,
    )
    .join('\n');
  const inflight = s.inflight ?? 0;
  // 账号级软冷却倒计时后缀（issue #305）：429 限流默认 60s，静态徽标停在
  // 「冷却中·上游限流(429)」误导用户；带 until 时补剩余秒数，组件内秒级跳字
  const coolingLeft =
    s.cooling && s.cooldown_until != null ? Math.max(0, s.cooldown_until - nowSec) : 0;
  const coolingSuffix = coolingLeft > 0 ? ` · ${fmtRemaining(coolingLeft)}` : '';
  return {
    showDisabled: s.disabled && !tokenInvalid,
    showHardCredit: !!s.hard_credit,
    showCooling: s.cooling,
    coolingSuffix,
    model:
      !accountLevel && first
        ? {
            // 单模型直接给「模型 + 恢复时刻」；多模型收成计数，明细全部放 hover
            text:
              modelCds.length === 1
                ? `限流 ${fmtModelName(first.model)} · 至 ${fmtUntilLabel(first.until, nowSec)}`
                : `限流 ${modelCds.length} 个模型`,
            title: detail,
          }
        : null,
    modelDetailTitle: detail || undefined,
    showCreditsExhausted: creditsExhausted,
    showCreditsExpired: creditsExpired,
    showInflight: running && selectable && inflight > 0,
    inflight,
    // 有模型级限流时不显示「就绪」：账号对其他模型可用，但打「就绪」会与旁边的
    // 「限流 X」徽标自相矛盾
    showReady: running && selectable && inflight === 0 && modelCds.length === 0,
  };
}

/** rfc3339 快照采集时间 → Unix 秒（无效/缺失返回 null = 快照未知，与后端 None 同口径 fail-open） */
export function rfc3339ToUnixSecs(v: string | null | undefined): number | null {
  if (!v) return null;
  const t = Date.parse(v);
  return Number.isNaN(t) ? null : Math.floor(t / 1000);
}

export function PoolHealthBadges({
  s,
  running,
  tokenInvalid = false,
  creditsFetchedAt,
}: {
  s?: PoolStatus;
  running: boolean;
  /** 凭证已失效（RefreshTokenBadge 已示，避免「已禁用」徽标重复） */
  tokenInvalid?: boolean;
  /** 积分快照采集时刻（Unix 秒，数据源对齐 PoolEntry.credits_fetched_at：Trae 视图
   *  为文件级 Unix 秒，WB/Qoder/CodeArts 视图为 rfc3339 串，经 rfc3339ToUnixSecs 归一）。
   *  缺失/未传 = 快照未知 → fail-open 不判死（与后端 None 口径一致） */
  creditsFetchedAt?: number | null;
}) {
  // 秒级跳字（复用 CooldownBadge 的既定模式）：429 限流默认仅 60s，静态徽标
  // 会停在初始剩余值误导用户；有账号级软冷却在倒计时时每秒重渲染刷新后缀。
  // hooks 必须在提前 return 之前无条件调用（React hooks 规则）
  const [, setTick] = useState(0);
  const nowSec = Math.floor(Date.now() / 1000);
  const ticking = !!s && s.cooling && s.cooldown_until != null && s.cooldown_until > nowSec;
  useEffect(() => {
    if (!ticking) return;
    const t = setInterval(() => setTick((n) => n + 1), 1000);
    return () => clearInterval(t);
  }, [ticking]);
  if (!s) return null;
  const plan = healthBadgePlan(
    s,
    Math.floor(Date.now() / 1000),
    running,
    tokenInvalid,
    creditsFetchedAt,
  );
  return (
    <>
      {plan.showDisabled && <Badge tone="red">已禁用</Badge>}
      {plan.showHardCredit && (
        <Badge tone="red" title={plan.modelDetailTitle}>
          积分耗尽·次日04:00恢复
        </Badge>
      )}
      {plan.showCooling && (
        <Badge tone="amber" title={plan.modelDetailTitle}>
          冷却中·{cooldownReasonLabel(s.cooldown_reason)}
          {plan.coolingSuffix}
        </Badge>
      )}
      {plan.model && (
        <Badge tone="amber" title={plan.model.title}>
          {plan.model.text}
        </Badge>
      )}
      {plan.showCreditsExhausted && <Badge tone="amber">零积分</Badge>}
      {plan.showCreditsExpired && <Badge tone="amber">积分已过期</Badge>}
      {plan.showInflight && <Badge tone="amber">在途 {plan.inflight}</Badge>}
      {plan.showReady && <Badge tone="green">就绪</Badge>}
    </>
  );
}
