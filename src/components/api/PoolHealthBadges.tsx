import { Badge } from '../ui';
import type { PoolStatus } from '../../types';

/**
 * 池账号运行时健康徽标（三池共用：Trae/Buddy/Qoder）
 *
 * 后端可观测字段：disabled（落库禁用，需重新登录）、sync_disabled（docker 镜像语义：
 * 运行态热禁用，网关 note_error/一键禁用置位，可重新启用探测恢复）、hard_credit（积分耗尽
 * 硬冷却，次日 04:00 自动恢复探测 F-29 v1.2）、cooling + cooldown_reason（软冷却）、
 * credits / credits_expire_at（零积分 / 积分过期）、inflight（在途并发）。
 * 可选口径对齐后端 pool::selectable——任一不可选条件命中即不显示「就绪」，
 * 杜绝「界面就绪、实际取不到号」的可观测盲点。
 *
 * B2 审查修复（口径背离）：后端对「积分已过期」仅在快照新鲜（reserve_filter_active
 * ≤24h，aiwork-core pool.rs）时才过滤，陈旧/缺失快照 fail-open 实际放行——前端同步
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

/**
 * 快照采集时间 → Unix 秒。名义 rfc3339，但对 WB 侧 now_ts() 空格分隔裸串
 *（"2026-09-15 10:00:00"，wb_credits 落库口径）兜底：首解失败时把首个空格
 * 替换为 'T' 重试（按本地时区解析，与后端 parse_ts_loose Local 口径一致）。
 * 无效/缺失返回 null = 快照未知，与后端 None 同口径 fail-open。
 * 直接 Date.parse 空格裸串在 Safari 等严格引擎下返回 NaN，会把后端可解析的
 * 新鲜快照误判未知（fail-open 反向盲点），故补兜底臂。
 */
export function rfc3339ToUnixSecs(v: string | null | undefined): number | null {
  if (!v) return null;
  let t = Date.parse(v);
  if (Number.isNaN(t) && v.includes(' ')) t = Date.parse(v.replace(' ', 'T'));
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
  if (!s) return null;
  const nowSec = Math.floor(Date.now() / 1000);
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
    !s.sync_disabled &&
    !s.cooling &&
    !s.hard_credit &&
    !creditsExhausted &&
    !(creditsExpired && snapshotFresh);
  return (
    <>
      {s.disabled && !tokenInvalid && <Badge tone="red">已禁用</Badge>}
      {s.sync_disabled && (
        <Badge tone="amber" title="网关运行期禁用：转发侧已跳过该账号；可重新启用探测恢复">
          禁用·运行态
        </Badge>
      )}
      {s.hard_credit && <Badge tone="red">积分耗尽·次日04:00恢复</Badge>}
      {s.cooling && (
        <Badge tone="amber">冷却中·{cooldownReasonLabel(s.cooldown_reason)}</Badge>
      )}
      {creditsExhausted && <Badge tone="amber">零积分</Badge>}
      {creditsExpired && <Badge tone="amber">积分已过期</Badge>}
      {running &&
        selectable &&
        ((s.inflight ?? 0) > 0 ? (
          <Badge tone="amber">在途 {s.inflight}</Badge>
        ) : (
          <Badge tone="green">就绪</Badge>
        ))}
    </>
  );
}
