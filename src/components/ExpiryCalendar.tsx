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

export default function ExpiryCalendar({ items, emptyHint }: { items: ExpiryItem[]; emptyHint?: string }) {
  // expire_ts=null（上游无到期数据，issue #260）不再静默过滤——排序置末尾，
  // 以「到期未知」段位展示（此前过滤会让「余额有值、明细缺失」完全不可见）。
  // 截断（2026-12-16 审查 L-2）：真实包条目 ≥ 窗口上限时「到期未知」汇总条目
  // 会被整体截掉，而 KPI/明细行的「积分包」计数已含它——先按真实包取满
  // 上限-未知条数，未知汇总条目始终保留
  const MAX_ROWS = 30;
  // 真实条目保底配额：未知条目再多（多账号差额/CodeArts 包级条目可达 ≥30），
  // 也给最近到期的真实条目（含已过期/即将到期）留 5 行——真实到期是最具
  // 行动价值的预警，不得被「到期未知」段位整体挤出
  const REAL_FLOOR = 5;
  const sorted = useMemo(() => {
    const unknown = items.filter((it) => it.expire_ts == null);
    const realCount = items.length - unknown.length;
    const realCap = Math.min(
      Math.max(MAX_ROWS - Math.min(unknown.length, MAX_ROWS), Math.min(realCount, REAL_FLOOR)),
      MAX_ROWS,
    );
    const unknownCap = Math.min(unknown.length, MAX_ROWS - realCap);
    const real = [...items]
      .filter((it) => it.expire_ts != null)
      .sort((a, b) => (a.expire_ts ?? 0) - (b.expire_ts ?? 0))
      .slice(0, realCap);
    return [...real, ...unknown.slice(0, unknownCap)];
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
    </div>
  );
}
