import { useMemo } from 'react';
import { CalendarClock } from 'lucide-react';
import { Badge } from './ui';

/**
 * F-13 到期日历（跨应用通用组件，批次1）：token / 积分包 / 会员三类到期统一展示。
 * 不引第三方日历库：按月分组的倒序列表 + 倒计时徽标，主题类全走 Tailwind dark:。
 */

export interface ExpiryItem {
  /** 唯一 key */
  key: string;
  /** 展示名（账号名 / 包名） */
  label: string;
  /** 类别徽标文本（如 accessToken / 积分包 / 会员） */
  kind: string;
  /** 过期时间（Unix 秒） */
  expire_ts: number | null;
  /** 附注（如剩余额度） */
  note?: string | null;
}

function daysUntil(ts: number): number {
  return Math.ceil((ts * 1000 - Date.now()) / 86400000);
}

function fmtDate(ts: number): string {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}/${String(d.getMonth() + 1).padStart(2, '0')}/${String(d.getDate()).padStart(2, '0')}`;
}

function toneOf(days: number): 'red' | 'amber' | 'slate' {
  if (days <= 0) return 'red';
  if (days <= 7) return 'amber';
  return 'slate';
}

/** 长期有效哨兵时间戳（2100-01-01，与后端 pack_to_detail / CreditCell 口径一致） */
const PERPETUAL_TS = 4102444800;

/** 展示行数上限（正常形态合计 ≤ 30；unknown > 25 时为保底真实条目合计可略超，见下） */
const MAX_ROWS = 30;

export default function ExpiryCalendar({ items, emptyHint }: { items: ExpiryItem[]; emptyHint?: string }) {
  // expire_ts=null（上游无到期数据，issue #260）不再静默过滤——排序置末尾，
  // 以「到期未知」段位展示（此前过滤会让「余额有值、明细缺失」完全不可见）。
  // 真实条目保底配额：未知条目再多（多账号差额/CodeArts 包级条目可达 ≥30），
  // 也给最近到期的真实条目（含已过期/即将到期）留 5 行——真实到期是最具
  // 行动价值的预警，不得被「到期未知」段位整体挤出
  const REAL_FLOOR = 5;
  // 截断算法（移植 main a64f0157 审查问题3 一次到位）：已知项与未知项分开处理——
  // ① 已知项单独排序（比较器只见非 null 值，双 null 相减 NaN 消除）后截断，
  //    被截断的恒是最远的已知到期项，不再误伤置末的「到期未知」；
  // ② 未知条目不占截断名额、全量展示（expire_ts=null 无倒计时语义，溢出无害）；
  // ③ 真实条目保底 REAL_FLOOR：未知/包级条目 ≥30 时反向挤光全部真实到期预警
  //    的极端形态不得发生。注意（注释口径与实现对齐，docker 批审查修复）：unknown
  //    > 25 时 knownQuota 被 REAL_FLOOR 钳制，合计可超 MAX_ROWS——未知全量展示
  //    优先级高于上限恒等式；已知项超限时补「另有 N 条已知到期项未展示」提示
  const { sorted, hiddenKnown, shownKnownCount } = useMemo(() => {
    const known = items.filter(
      (it): it is ExpiryItem & { expire_ts: number } => it.expire_ts != null,
    );
    const unknown = items.filter((it) => it.expire_ts == null);
    known.sort((a, b) => a.expire_ts - b.expire_ts);
    // 已知配额 = 上限 − 未知条数，但不低于保底；未知条目本身超上限时已知配额
    // 取保底（合计可能略超 30——未知全量展示优先级高于上限恒等式，与「不占
    // 截断名额」语义一致）
    const knownQuota = Math.max(MAX_ROWS - unknown.length, REAL_FLOOR);
    const shownKnown = known.slice(0, knownQuota);
    return {
      sorted: [...shownKnown, ...unknown],
      hiddenKnown: known.length - shownKnown.length,
      // 实际展示的已知条数（knownQuota 被 REAL_FLOOR 钳制时不等于 MAX_ROWS，
      // 页脚提示须用真实值，避免「仅显示最近 30 条」与实际 5 条不符）
      shownKnownCount: shownKnown.length,
    };
  }, [items]);

  if (sorted.length === 0) {
    return (
      <p className="py-6 text-center text-xs text-slate-400">
        {emptyHint ?? '暂无到期项：待账号录入凭证并完成签到/积分查询后展示。'}
      </p>
    );
  }

  return (
    <div className="space-y-2">
      {sorted.map((it) => {
        const unknown = it.expire_ts == null;
        const perpetual = it.expire_ts != null && it.expire_ts >= PERPETUAL_TS;
        const days = it.expire_ts != null ? daysUntil(it.expire_ts) : Number.POSITIVE_INFINITY;
        const expired = !unknown && !perpetual && days <= 0;
        return (
          <div
            key={it.key}
            className="flex items-center gap-3 rounded-lg border border-slate-100 px-3 py-2 text-sm dark:border-zinc-800"
          >
            <CalendarClock
              size={15}
              className={
                expired
                  ? 'shrink-0 text-rose-500'
                  : !unknown && !perpetual && days <= 7
                    ? 'shrink-0 text-amber-500'
                    : 'shrink-0 text-slate-400'
              }
            />
            <div className="min-w-0 flex-1">
              <div className="truncate font-medium text-slate-700 dark:text-zinc-200">{it.label}</div>
              {it.note && <div className="truncate text-xs text-slate-400">{it.note}</div>}
            </div>
            <Badge tone="slate">{it.kind}</Badge>
            <span className={expired ? 'text-xs font-medium text-rose-500' : 'text-xs text-slate-500'}>
              {unknown ? '—' : perpetual ? '长期' : fmtDate(it.expire_ts!)}
            </span>
            <Badge tone={unknown || perpetual ? 'slate' : toneOf(days)}>
              {unknown ? '到期未知' : perpetual ? '长期有效' : expired ? '已过期' : days <= 7 ? `即将到期 ${days} 天` : `剩 ${days} 天`}
            </Badge>
          </div>
        );
      })}
      {hiddenKnown > 0 && (
        <p className="py-1.5 text-center text-xs text-slate-400">
          另有 {hiddenKnown} 条已知到期项未展示（已显示最近 {shownKnownCount} 条已知项）
        </p>
      )}
    </div>
  );
}
