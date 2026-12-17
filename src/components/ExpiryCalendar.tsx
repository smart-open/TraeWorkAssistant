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
  // expire_ts=null（上游无到期数据，issue #260）不再静默过滤——以「到期未知」段位
  // 展示在已知项之后（此前过滤会让「余额有值、明细缺失」完全不可见）。
  // 第四轮审查 D-M1：未知条目不参与 30 条截断——多账号场景已知项排满 30 条会把
  // 置末的未知条目整批截掉，修复目标被静默削弱；已知项单独排序截断（比较器只
  // 见非 null 值，双 null 的 NaN 比较结果隐患随之消除），超限补「另有 N 条」提示。
  const { visible, hiddenKnown } = useMemo(() => {
    const known = items
      .filter((it) => it.expire_ts != null)
      .sort((a, b) => a.expire_ts! - b.expire_ts!);
    const unknown = items.filter((it) => it.expire_ts == null);
    const shown = known.slice(0, 30);
    return { visible: [...shown, ...unknown], hiddenKnown: known.length - shown.length };
  }, [items]);

  if (visible.length === 0) {
    return (
      <p className="py-6 text-center text-xs text-slate-400">
        {emptyHint ?? '暂无到期项：待账号录入凭证并完成签到/积分查询后展示。'}
      </p>
    );
  }

  return (
    <div className="space-y-2">
      {visible.map((it) => {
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
        <p className="py-1 text-center text-xs text-slate-400">
          另有 {hiddenKnown} 条已知到期项未展示（按到期时间排序取前 30 条）
        </p>
      )}
    </div>
  );
}
