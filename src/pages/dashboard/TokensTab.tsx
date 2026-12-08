import { useEffect, useMemo, useState } from 'react';
import {
  Bar,
  Line,
  XAxis,
  YAxis,
  ComposedChart,
  ResponsiveContainer,
  Tooltip,
  CartesianGrid,
  Legend,
} from 'recharts';
import { Activity } from 'lucide-react';
import ChartFilterBar, { SOURCE_LABELS, type BoardSource } from '../../components/ChartFilterBar';
import ActivityHeatmap from '../../components/charts/ActivityHeatmap';
import ModelTrendChart from '../../components/charts/ModelTrendChart';
import { Badge, EmptyState, StatCard } from '../../components/ui';
import { useDateRange } from '../../hooks/useDateRange';
import { useIsDark } from '../../lib/useIsDark';
import { useAppStore } from '../../store';
import { api } from '../../lib/tauri';
import type { CodeartsUsageDailyRow, UsageDayView, UsageHistoryResult, WbTokenStats } from '../../types';
import type { PlatformScope } from './KpiRow';
import { buildModelTrend } from './modelTrend';

/**
 * Token 统计 Tab（credits-dashboard-plan.md §3.2/§5.2，批次 3 = issue #35 Bug2 用户可见修复）：
 * ① 总 Token 统计卡（总/输入/输出/缓存命中率；Trae 网关源条件渲染第 5 张
 *    「账单口径缓存」对账卡，issue #169）
 * ② Token 与调用趋势（双轴堆叠柱 + 调用虚线）
 * ③ 各模型消耗趋势（issue #160）④ 年度活动热力图。
 * 三源（口径不同，独立展示不合并）：
 * 本地 = workbuddy_token_stats（365 天，WorkBuddy 桌面端会话 `~/.workbuddy/projects` +
 *        CodeBuddy CLI `~/.codebuddy/projects` + CodeBuddy IDE 会话索引 requests[]
 *        `%LOCALAPPDATA%\CodeBuddyExtension\Data\`，mac 为 `~/Library/Application
 *        Support/CodeBuddyExtension/Data`（真机实测同构，见 codebuddy_ide_root）；
 *        未走本地记录的流量仍由「API网关」源单列）；
 * API 网关 = api_usage_stats / api_wb_usage_stats（90 天，代理转发口径；custom 池仅 API 服务页展示）；
 * 官网 = Trae usage_history token 字段（365 天）；CodeArts = 官网每日用量落库行
 *        （SyncUserDailyIndicators 天×账号×模型，input/output 拆分同供应商语义）；
 *        Buddy 官网无按日 token 明细（§8.2 诚实空态）。
 * 统一口径：总 Token = input + output + cache_write（官网/网关 cache_write 恒 0，即 input + output）；
 * 官网 input 按供应商语义假设已含缓存读取（与本地源一致），新增输入 = max(0, input − 缓存读取)。
 * issue #169：Trae 上游 2026-10-28 起 token_usage 事件显式下发 cached_tokens=0（账单侧
 * cache_read 正常计费），网关转发口径单请求无法恢复真实缓存值（不伪造，出站保持 0）。
 * Trae 平台网关源并列展示官网账单口径 cache_read 作对账参照（数据独立不混合）。
 */

const STACK_COLORS: Record<string, string> = {
  cache_read: '#6366f1',
  new_input: '#38bdf8',
  output: '#22c55e',
  cache_write: '#f59e0b',
  input: '#38bdf8',
};

const SEG_LABELS: Record<string, string> = {
  cache_read: '缓存读取',
  new_input: '新增输入',
  output: '输出',
  cache_write: '缓存写入',
  input: '输入',
};

function fmtTokens(n: number): string {
  if (!Number.isFinite(n)) return '0';
  if (Math.abs(n) >= 1e8) return `${(n / 1e8).toFixed(2)} 亿`;
  if (Math.abs(n) >= 1e4) return `${(n / 1e4).toFixed(1)} 万`;
  return n.toLocaleString('zh-CN');
}

/** 网关源按平台维度选取（Trae 池 / Buddy 池 / Qoder 池；custom 池仅 API 服务页 UsageStatsPanel 展示） */
function gwPoolsFor(gw: GatewayDays | null, scope: PlatformScope): UsageDayView[] {
  if (!gw) return [];
  return scope === 'trae' ? gw.trae : scope === 'buddy' ? gw.buddy : gw.qoder;
}

export interface GatewayDays {
  trae: UsageDayView[];
  buddy: UsageDayView[];
  qoder: UsageDayView[];
}

type DayAgg = { input: number; output: number; cache_read: number; cache_write: number; calls: number };
const emptyAgg = (): DayAgg => ({ input: 0, output: 0, cache_read: 0, cache_write: 0, calls: 0 });

export default function TokensTab({
  scope,
  source,
  usage,
  tokenStats,
  gateway,
  codeartsUsageRows,
  onCodeartsUsageRefresh,
}: {
  scope: PlatformScope;
  /** 激活数据源（源切换控件在页面第二层分类，Dashboard 承载；默认源按平台选择） */
  source: BoardSource;
  /** Trae 官网消耗明细（官网源 token 字段数据源） */
  usage: UsageHistoryResult | null;
  /** 本地 Token 统计（workbuddy_token_stats，365 天） */
  tokenStats: WbTokenStats | null;
  /** API 网关 Trae/Buddy/Qoder 池用量（90 天） */
  gateway: GatewayDays | null;
  /** CodeArts 官网每日用量明细行（官方源；天×账号×模型落库聚合，纯缓存零网络） */
  codeartsUsageRows: CodeartsUsageDailyRow[] | null;
  /** CodeArts 用量落库行定向重查（空态同步成功后回调，Dashboard 提供） */
  onCodeartsUsageRefresh?: () => void | Promise<void>;
}) {
  const isDark = useIsDark();
  const pushToast = useAppStore((s) => s.pushToast);
  const { range, setRange, startStr, todayStr, dateList } = useDateRange('7d');
  const [modelFilter, setModelFilter] = useState('');
  // CodeArts 官方源空数据同步引导（与 SessionsTab 同款：一键同步官网每日用量）
  const [syncing, setSyncing] = useState(false);
  // 切源时清空模型筛选：旧源的模型在新源列表中不存在，残留会让趋势静默归零（审查修复）
  useEffect(() => setModelFilter(''), [source]);

  // 精确等值（四平台扩展）：二元取反会让 qoder/codearts 页同时命中 trae/buddy 分支
  const traeActive = scope === 'trae';
  const buddyActive = scope === 'buddy';
  const codeartsActive = scope === 'codearts';
  const inRange = (date: string) => date >= startStr && date <= todayStr;

  // ---- 源可用性（§8 诚实空态兜底；源禁用说明在页面第二层分类的切换控件上）----
  const localUnavailable = source === 'local' && !buddyActive;
  const officialUnavailable = source === 'official' && !traeActive && !codeartsActive;

  // ---- 范围 × 模型 × 平台 聚合 ----
  const agg = useMemo(() => {
    const byDate = new Map<string, DayAgg>();
    // 各模型消耗趋势（issue #160）：模型 → 日期 → 数值（恒为全模型，不随模型筛选联动）
    const modelByDate = new Map<string, Map<string, number>>();
    const addModelDay = (date: string, model: string, v: number) => {
      let m = modelByDate.get(model);
      if (!m) {
        m = new Map();
        modelByDate.set(model, m);
      }
      m.set(date, (m.get(date) ?? 0) + v);
    };
    const addDay = (date: string, p: DayAgg) => {
      const cur = byDate.get(date) ?? emptyAgg();
      cur.input += p.input;
      cur.output += p.output;
      cur.cache_read += p.cache_read;
      cur.cache_write += p.cache_write;
      cur.calls += p.calls;
      byDate.set(date, cur);
    };

    if (source === 'local' && buddyActive && tokenStats) {
      for (const [model, points] of Object.entries(tokenStats.daily_by_model)) {
        for (const p of points) {
          if (!p.date || !inRange(p.date)) continue;
          // 趋势恒为全模型（总 Token 口径 = input + output + cache_write），先累积再走模型筛选
          addModelDay(p.date, model, (p.input ?? 0) + (p.output ?? 0) + (p.cache_write ?? 0));
          if (modelFilter && model !== modelFilter) continue;
          addDay(p.date, {
            input: p.input ?? 0,
            output: p.output ?? 0,
            cache_read: p.cache_read ?? 0,
            cache_write: p.cache_write ?? 0,
            calls: p.calls ?? 0,
          });
        }
      }
    }
    let reconciled = 0;
    let reconciledInput = 0;
    if (source === 'gateway') {
      for (const day of gwPoolsFor(gateway, scope)) {
        if (!inRange(day.date)) continue;
        // issue #169 审查修复：缓存读取数据驱动（UsageDayView.cached_tokens），不再硬编码 0；
        // Trae 池当前上游显式下发 0（展示如实为 0），WB/Qoder 池有真实入账
        addDay(day.date, {
          input: day.prompt_tokens,
          output: day.completion_tokens,
          cache_read: day.cached_tokens ?? 0,
          cache_write: 0,
          calls: day.total_requests,
        });
        // issue #251：get_session_usage 请求级回查对账值（独立维度，不混入 cache_read
        // 的堆叠/命中率计算；Trae 池上游 SSE 缓存恒 0，真实命中在此展示）
        reconciled += day.reconciled_cached_tokens ?? 0;
        // 回查口径命中率分母（同一账单快照的 input 差值，与 reconciled 同源）
        reconciledInput += day.reconciled_input_tokens ?? 0;
        for (const m of day.models) {
          // 趋势图恒为全模型；网关源无按模型 token 明细，趋势口径 = 请求数（§3.1 同款诚实声明）
          addModelDay(day.date, m.name, m.requests);
        }
      }
    }
    // Trae 网关源的账单口径缓存对账（issue #169）：官网 usage_history 的 cache_read
    // 是官方计费的真实缓存值；网关转发口径 cached_tokens 恒 0（上游事件层不携带）。
    // 独立维度累计（不混入 agg.cache_read 的堆叠/命中率计算），仅对账卡展示；
    // 命中率分母同源取官网 input（供应商语义已含缓存读取）。
    // days 按自然日去重：accounts × daily 双层循环下多账号同日有缓存会重复计数
    const billingCacheRead = { total: 0, input: 0, days: 0 };
    const billingCacheDays = new Set<string>();
    if (source === 'gateway' && traeActive && usage) {
      for (const a of usage.accounts) {
        for (const d of a.daily) {
          if (!inRange(d.date)) continue;
          billingCacheRead.total += d.cache_read_tokens;
          billingCacheRead.input += d.input_tokens;
          if (d.cache_read_tokens > 0) billingCacheDays.add(d.date);
        }
      }
      billingCacheRead.days = billingCacheDays.size;
    }
    if (source === 'official' && traeActive && usage) {
      for (const a of usage.accounts) {
        for (const d of a.daily) {
          if (!inRange(d.date)) continue;
          addDay(d.date, {
            input: d.input_tokens,
            output: d.output_tokens,
            cache_read: d.cache_read_tokens,
            cache_write: 0,
            calls: d.sessions,
          });
        }
      }
    }
    // CodeArts 官方源：官网每日用量落库行（天×账号×模型；pt/ct 为服务端拆分的输入/输出
    // token 计数，input 按供应商语义含缓存读取 → 与 Trae 官网源同口径拆缓存读取+新增输入）
    if (source === 'official' && codeartsActive && codeartsUsageRows) {
      for (const r of codeartsUsageRows) {
        if (!inRange(r.date.slice(0, 10))) continue;
        addModelDay(r.date.slice(0, 10), r.model, (r.pt ?? 0) + (r.ct ?? 0));
        if (modelFilter && r.model !== modelFilter) continue;
        addDay(r.date.slice(0, 10), {
          input: r.pt ?? 0,
          output: r.ct ?? 0,
          cache_read: 0,
          cache_write: 0,
          // 与 CreditsTab 官方源同口径：仅统计有 token 产出的行（pt=ct=0 的行
          // 多为官方归因残行，计成调用会虚高且两 Tab 计数不一致）
          calls: (r.pt ?? 0) > 0 || (r.ct ?? 0) > 0 ? 1 : 0,
        });
      }
    }
    let input = 0, output = 0, cache_read = 0, cache_write = 0, calls = 0;
    for (const v of byDate.values()) {
      input += v.input;
      output += v.output;
      cache_read += v.cache_read;
      cache_write += v.cache_write;
      calls += v.calls;
    }
    return { byDate, modelByDate, input, output, cache_read, cache_write, calls, reconciled, reconciledInput, billingCacheRead };
  }, [source, buddyActive, traeActive, codeartsActive, tokenStats, gateway, scope, usage, codeartsUsageRows, modelFilter, startStr, todayStr]);

  // ---- 口径派生：总 Token / 缓存命中率 / 堆叠段 ----
  // 统一口径：总 Token = input + output + cache_write（官网/网关 cache_write 恒 0）；
  // 官网 input 假设已含缓存读取（与本地源供应商语义一致），不重复计。
  const totalTokens = agg.input + agg.output + agg.cache_write;
  // 网关源：仅当有真实缓存入账（WB/Qoder 池）才计算，转发口径恒 0（Trae 上游未
  // 下发）保持 '—'——0 数据与「无缓存字段」不可区分，展示 0.0% 反而误导；
  // CodeArts 官方源上游无缓存拆分（cache_read 恒 0，非真实命中率）：同样置 null
  // 展示 '—'，避免虚构 0.0% 让用户误判缓存功能异常
  const hitRate =
    agg.input > 0 && (source !== 'gateway' || agg.cache_read > 0) && !codeartsActive
      ? agg.cache_read / agg.input
      : null;
  // Trae 网关源回查口径缓存命中率（issue #251 报告者判据「取得到就显示真数」）：
  // 分子分母同为 get_session_usage 差值对账（Δcache/Δinput），同源自洽、不与
  // SSE 口径混算（SSE prompt_tokens 与账单 input 语义不同源）。任一为 0
  // （未回查/取不到）时置 null 保持 '—'（fail-open，不降级成 0%）
  const reconciledHitRate =
    source === 'gateway' && traeActive && agg.reconciled > 0 && agg.reconciledInput > 0
      ? agg.reconciled / agg.reconciledInput
      : null;
  const displayHitRate = hitRate ?? reconciledHitRate;
  // Trae 网关源账单口径缓存命中率（issue #169 对账）：官方账单 cache_read / 官网 input
  // （官网 input 按供应商语义已含缓存读取，与官网源 hitRate 同分母口径）。转发口径恒 0
  // 时用户在此直接看到真实命中率
  const billingHitRate =
    traeActive && agg.billingCacheRead.total > 0 && agg.billingCacheRead.input > 0
      ? agg.billingCacheRead.total / agg.billingCacheRead.input
      : null;
  const segments =
    source === 'local'
      ? (['cache_read', 'new_input', 'output', 'cache_write'] as const)
      : source === 'gateway'
        ? (['input', 'output'] as const)
        : (['cache_read', 'new_input', 'output'] as const);

  // ---- 趋势数据（堆叠柱 + 调用虚线）----
  const trend = useMemo(
    () =>
      dateList.map((date) => {
        const a = agg.byDate.get(date) ?? emptyAgg();
        const row: Record<string, number | string> = {
          label:
            range === 'year'
              ? `${+date.slice(0, 4)}/${+date.slice(5, 7)}/${+date.slice(8, 10)}`
              : `${+date.slice(5, 7)}/${+date.slice(8, 10)}`,
          calls: a.calls,
        };
        // local/official：input 均按供应商语义含缓存读取，拆分为 缓存读取 + 新增输入（柱总高 = input + output，与总卡一致）
        if (source === 'local' || source === 'official') {
          row.cache_read = a.cache_read;
          row.new_input = Math.max(0, a.input - a.cache_read);
          row.output = a.output;
          if (source === 'local') row.cache_write = a.cache_write;
        } else {
          row.input = a.input;
          row.output = a.output;
        }
        return row;
      }),
    [dateList, range, agg, source],
  );
  const chartEmpty = trend.every((d) => (d.calls as number) === 0 && segments.every((k) => !(d[k] as number)));
  const showDots = range === 'today' || range === '7d';

  // ---- 各模型消耗趋势（issue #160：日 × 模型折线，Top8 + 其他聚合）----
  // local / CodeArts 官网每日用量 = 按模型 token（总 Token 口径：input + output + cache_write）；
  // gateway = 请求数（无按模型 token 明细，诚实声明）；Trae official 无按模型明细 → 诚实空态。
  // 恒为全模型，不随模型筛选联动。
  const hasModelDaily = source === 'local' || source === 'gateway' || (source === 'official' && codeartsActive);
  const modelTrend = useMemo(
    () => buildModelTrend(agg.modelByDate, dateList, range),
    [agg.modelByDate, dateList, range],
  );
  const modelFmt = source === 'gateway' ? (n: number) => n.toLocaleString('zh-CN') : fmtTokens;
  const modelUnitLabel = source === 'gateway' ? '请求数' : 'tokens';

  // ---- 会话/请求总数（三源统一按所选区间过滤——local=365 天/gateway=90 天窗口的
  // 全量口径会让徽标不随区间切换，与同屏按区间统计的卡片互相矛盾；且 official
  // 原实现就按区间过滤，三源必须同口径）----
  const sessions = useMemo(() => {
    if (source === 'local') {
      if (!tokenStats) return null;
      return tokenStats.daily.reduce(
        (s, d) => (d.date && inRange(d.date) ? s + d.calls : s),
        0,
      );
    }
    if (source === 'gateway')
      return gwPoolsFor(gateway, scope).reduce(
        (s, d) => (inRange(d.date) ? s + d.total_requests : s),
        0,
      );
    if (!traeActive || !usage) return null;
    return usage.accounts.reduce(
      (s, a) => s + a.daily.reduce((x, d) => (inRange(d.date) ? x + d.sessions : x), 0),
      0,
    );
  }, [source, tokenStats, gateway, scope, usage, traeActive, startStr, todayStr]);

  // ---- 年度热力图（全量历史，不受区间筛选影响；local 受模型筛选，与原 TokenStatsPanel 一致）----
  const heatValues = useMemo(() => {
    const m = new Map<string, number>();
    if (source === 'local' && buddyActive && tokenStats) {
      const fill = (pts: { date?: string; total?: number }[]) =>
        pts.forEach((p) => p.date && m.set(p.date, (m.get(p.date) ?? 0) + (p.total ?? 0)));
      if (modelFilter) fill(tokenStats.daily_by_model[modelFilter] ?? []);
      else fill(tokenStats.daily);
    } else if (source === 'gateway') {
      for (const d of gwPoolsFor(gateway, scope)) {
        m.set(d.date, (m.get(d.date) ?? 0) + d.prompt_tokens + d.completion_tokens);
      }
    } else if (source === 'official' && traeActive && usage) {
      for (const a of usage.accounts) {
        for (const d of a.daily) {
          m.set(d.date, (m.get(d.date) ?? 0) + d.input_tokens + d.output_tokens);
        }
      }
    } else if (source === 'official' && codeartsActive && codeartsUsageRows) {
      for (const r of codeartsUsageRows) {
        const date = r.date.slice(0, 10);
        m.set(date, (m.get(date) ?? 0) + (r.pt ?? 0) + (r.ct ?? 0));
      }
    }
    return m;
  }, [source, buddyActive, traeActive, codeartsActive, tokenStats, gateway, scope, usage, codeartsUsageRows, modelFilter]);

  // ---- 覆盖窗口标注（§8.1；Qoder 仅网关源有数据，本地/官网空态不显示窗口文案）----
  const coverage =
    scope === 'qoder' && source !== 'gateway'
      ? ''
      : source === 'local'
        ? `本地 ${tokenStats?.window_days ?? 365} 天（~/.workbuddy + ~/.codebuddy 会话）`
        : source === 'gateway'
          ? '网关 90 天'
          : codeartsActive
            ? `CodeArts 官网用量 ${codeartsUsageRows?.length ?? 0} 行`
            : 'Trae 365 天 · Buddy 无接口';

  const tooltipStyle = {
    fontSize: 12,
    borderRadius: 10,
    border: `1px solid ${isDark ? '#3f3f46' : '#e2e8f0'}`,
    background: isDark ? '#18181b' : '#fff',
    color: isDark ? '#e4e4e7' : '#1e293b',
    boxShadow: '0 6px 16px rgba(0,0,0,0.1)',
    padding: '8px 12px',
  } as const;
  const axisProps = {
    tick: { fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' },
    axisLine: { stroke: isDark ? '#3f3f46' : '#e2e8f0' },
    tickLine: false,
  } as const;

  // Qoder 官网无 token 接口、本地日志 token 恒为 0；唯一可用数据源是 API 网关 Qoder 池
  //（issue #82 T2.4：网关从上游 usage 落库 prompt/completion tokens），网关源正常渲染
  const qoderUnavailable = scope === 'qoder' && source !== 'gateway';
  const unavailableHint =
    qoderUnavailable
      ? { title: 'Qoder 暂无 Token 统计数据源', hint: 'Qoder 官网未提供 token 用量接口；本地日志的 token 字段恒为占位 0（官方模型计费在服务端）。请切换「API网关」源查看经本地网关转发请求实测落库的 token 统计。' }
      : localUnavailable
        ? { title: '本地源无 Trae 数据', hint: '本地源 = WorkBuddy 桌面端 + CodeBuddy IDE 会话统计；Trae 无本地源，切「官网」查看 Trae token 明细。' }
        : officialUnavailable
          ? { title: 'Buddy 官网未提供按日明细接口', hint: 'Token 的 input/output 日明细官网仅 Trae 提供；Buddy 请切「本地」或「API网关」源。' }
          : null;

  return (
    <div className="card p-5">
      <ChartFilterBar
        title="Token 统计"
        icon={<Activity size={16} className="text-indigo-500" />}
        badges={
          <>
            <Badge tone="slate">{SOURCE_LABELS[source]}源</Badge>
            {source === 'local' && tokenStats && (
              <>
                <Badge tone="slate">{tokenStats.files_scanned} 个会话文件</Badge>
                {tokenStats.parse_errors > 0 && <Badge tone="amber">{tokenStats.parse_errors} 行解析失败</Badge>}
              </>
            )}
            {source === 'gateway' && (
              <Badge tone="slate">
                {scope === 'trae' ? 'Trae 池' : scope === 'buddy' ? 'Buddy 池' : 'Qoder 池'} · {gwPoolsFor(gateway, scope).length} 个日桶
              </Badge>
            )}
            {source === 'official' && usage?.cached && <Badge tone="slate">纯缓存读取</Badge>}
          </>
        }
        sessions={sessions}
        models={
          // 仅 local 有按模型过滤语义；网关源无按模型 token 明细（趋势恒为全模型、
          // 总卡/热力图也不响应筛选），渲染下拉是哑控件——不传，由 ChartFilterBar
          // 在空列表时不渲染下拉
          source === 'local'
            ? (tokenStats?.models ?? []).map((m) => m.key ?? '').filter(Boolean)
            : source === 'gateway'
              ? [...new Set(gwPoolsFor(gateway, scope).flatMap((d) => d.models.map((m) => m.name)))].sort()
              : codeartsActive
                ? [...new Set((codeartsUsageRows ?? []).map((r) => r.model).filter(Boolean))].sort()
                : []
        }
        modelFilter={modelFilter}
        onModelFilter={setModelFilter}
        range={range}
        onRange={setRange}
        extra={coverage ? <span className="hidden text-xs text-slate-400 lg:inline">{coverage}</span> : undefined}
      />

      {unavailableHint ? (
        <EmptyState icon={<Activity size={22} />} title={unavailableHint.title} hint={unavailableHint.hint} />
      ) : (
        <>
          {/* ① 总 Token 统计卡（4 卡；Trae 网关源追加「账单口径缓存」对账卡 = 5 卡） */}
          <div className="grid grid-cols-2 gap-3 xl:grid-cols-4">
            <StatCard
              label="总 Token"
              value={fmtTokens(totalTokens)}
              hint={`${agg.calls.toLocaleString()} 次${source === 'gateway' ? '请求' : '调用'}`}
              tone="brand"
            />
            <StatCard
              label="输入 Token"
              value={fmtTokens(agg.input)}
              hint={source !== 'gateway' ? `其中缓存读取 ${fmtTokens(agg.cache_read)}` : undefined}
              tone="violet"
            />
            <StatCard
              label="输出 Token"
              value={fmtTokens(agg.output)}
              hint={source === 'local' ? `缓存写入 ${fmtTokens(agg.cache_write)}` : undefined}
              tone="green"
            />
            <StatCard
              label="缓存命中率"
              value={displayHitRate != null ? `${(displayHitRate * 100).toFixed(1)}%` : '—'}
              hint={
                source === 'gateway'
                  ? // 审查修复：缓存提示数据驱动——WB/Qoder 池 cached_tokens 有真实入账，
                    // 不得在值 > 0 时仍断言「上游未下发为 0」（Qoder 页默认网关源）
                    `转发口径缓存 ${fmtTokens(agg.cache_read)}` +
                    (agg.cache_read > 0 ? '' : '（上游未下发，如实保持 0）') +
                    // issue #251：get_session_usage 请求级回查对账值（session 差值口径，
                    // 独立维度）——Trae 池上游 SSE 恒 0 时在此直接看到真实缓存命中；
                    // 有回查数据时上值即命中率 = Δcache/Δinput（回查口径，非 SSE 口径）
                    (agg.reconciled > 0 ? ` · 实时回查 ${fmtTokens(agg.reconciled)}` : '') +
                    (agg.billingCacheRead.total > 0
                      ? ` · 账单口径 ${fmtTokens(agg.billingCacheRead.total)}`
                      : '')
                  : source === 'official'
                    ? '口径：缓存读取 / 输入总量（假设官网 input 已含缓存读取）'
                    : '口径：缓存读取 / 输入总量'
              }
              tone="amber"
            />
            {/* Trae 网关源账单口径缓存对账卡（issue #169）：转发口径恒 0，官方账单
                cache_read 真实计费；独立卡片并列展示，不混入转发口径统计 */}
            {source === 'gateway' && traeActive && (
              <StatCard
                label="账单口径缓存"
                value={fmtTokens(agg.billingCacheRead.total)}
                hint={
                  agg.billingCacheRead.total > 0
                    ? `Trae 官网计费 cache_read · ${agg.billingCacheRead.days} 天有缓存 · 命中率 ${billingHitRate != null ? `${(billingHitRate * 100).toFixed(1)}%` : '—'}`
                    : usage == null
                      ? '官网明细未加载或加载失败（点「刷新数据」重试后仍为空再视为无记录）'
                      : '官网明细暂无缓存记录（点「刷新数据」拉取消耗明细）'
                }
                tone="violet"
              />
            )}
          </div>

          {/* ② Token 与调用趋势（双轴：堆叠柱 + 调用虚线） */}
          <div className="mt-5">
            <div className="mb-2 text-sm font-medium">Token 与调用趋势</div>
            {chartEmpty ? (
              <EmptyState
                icon={<Activity size={22} />}
                title="暂无趋势数据"
                hint={
                  source === 'local'
                    ? '本地会话产生用量后这里会展示逐日 Token 构成与调用次数。'
                    : source === 'gateway'
                      ? '网关代理转发产生用量后展示（保留 90 天）；可在 API 服务页查看实时用量。'
                      : codeartsActive
                        ? '尚未同步 CodeArts 官网每日用量数据，点击下方按钮同步后即可查看。'
                        : '点击右上角「刷新数据」增量拉取 Trae 官网 token 明细。'
                }
              >
                {source === 'official' && codeartsActive && chartEmpty && (
                  <button
                    className="btn btn-primary !text-xs"
                    disabled={syncing}
                    onClick={() => {
                      setSyncing(true);
                      api.codearts
                        .usageSync(undefined, true)
                        .then((r) => {
                          pushToast(
                            r.ok_count > 0 ? 'success' : 'error',
                            r.ok_count > 0
                              ? `同步完成：${r.ok_count}/${r.accounts.length} 个账号成功`
                              : `同步失败：${r.message || '所有账号均未成功，请检查账号凭据'}`,
                          );
                          // 手动同步不触发 board-data-synced 事件（仅调度任务发射），
                          // 成功后立即重查落库缓存刷新趋势（对齐 SessionsTab 同款按钮）
                          if (r.ok_count > 0) void onCodeartsUsageRefresh?.();
                        })
                        .catch((err) => pushToast('error', `同步失败：${String(err)}`))
                        .finally(() => setSyncing(false));
                    }}
                  >
                    {syncing ? '同步中…' : '同步官方用量'}
                  </button>
                )}
              </EmptyState>
            ) : (
              <div className="h-64">
                <ResponsiveContainer>
                  <ComposedChart data={trend} margin={{ top: 12, right: 8, left: 0, bottom: 4 }}>
                    <CartesianGrid strokeDasharray="3 3" stroke={isDark ? '#3f3f46' : '#e2e8f0'} opacity={0.25} vertical={false} />
                    <XAxis dataKey="label" {...axisProps} minTickGap={24} />
                    <YAxis yAxisId="tokens" {...axisProps} axisLine={false} width={56} tickFormatter={(v: number) => fmtTokens(v)} />
                    <YAxis yAxisId="calls" orientation="right" {...axisProps} axisLine={false} width={40} />
                    <Tooltip
                      contentStyle={tooltipStyle}
                      formatter={(v: number, name: string) => [
                        name === 'calls' ? String(v) : fmtTokens(v),
                        SEG_LABELS[name] ?? (name === 'calls' ? '调用次数' : name),
                      ]}
                    />
                    <Legend wrapperStyle={{ fontSize: 12 }} />
                    {segments.map((k) => (
                      <Bar
                        key={k}
                        yAxisId="tokens"
                        dataKey={k}
                        stackId="t"
                        name={SEG_LABELS[k]}
                        fill={STACK_COLORS[k]}
                        maxBarSize={22}
                      />
                    ))}
                    <Line yAxisId="calls" type="monotone" dataKey="calls" name="调用次数" stroke="#f43f5e" strokeWidth={1.5} strokeDasharray="5 3" dot={false} />
                  </ComposedChart>
                </ResponsiveContainer>
              </div>
            )}
          </div>

          {/* ③ 各模型消耗趋势（issue #160：日 × 模型折线；official 无按模型 token 明细 → 诚实空态） */}
          <div className="mt-5 border-t border-slate-100 pt-4 dark:border-zinc-800">
            <div className="mb-2 flex items-center gap-2">
              <h4 className="text-sm font-medium">各模型消耗趋势</h4>
              {hasModelDaily && modelTrend.series.length > 0 && (
                <span className="text-xs text-slate-400">所选区间 · Top8 + 其他 · 口径 = {modelUnitLabel}</span>
              )}
              {source === 'gateway' && <Badge tone="amber">网关源无按模型 token 明细，口径 = 请求数</Badge>}
            </div>
            {!hasModelDaily ? (
              <EmptyState
                icon={<Activity size={22} />}
                title="官网源无按模型 token 明细"
                hint="官网日粒度仅 input/output/cache 汇总，无按模型拆分；模型趋势请切「本地」或「API网关」源。"
              />
            ) : modelTrend.series.length === 0 ? (
              <EmptyState
                icon={<Activity size={22} />}
                title="暂无模型趋势数据"
                hint={
                  source === 'gateway'
                    ? '该区间暂无网关请求记录。'
                    : source === 'official' && codeartsActive
                      ? '该范围内暂无官网用量记录（含模型维度）。'
                      : '该范围内暂无本地 Token 记录。'
                }
              />
            ) : (
              <ModelTrendChart rows={modelTrend.rows} series={modelTrend.series} showDots={showDots} fmtValue={modelFmt} />
            )}
          </div>

          {/* ④ 年度活动热力图 */}
          <div className="mt-5 border-t border-slate-100 pt-4 dark:border-zinc-800">
            <div className="mb-2">
              <h4 className="text-sm font-medium">年度活动热力图</h4>
            </div>
            <ActivityHeatmap
              values={heatValues}
              unit="tokens"
              fmtValue={fmtTokens}
              emptyHint={
                source === 'local'
                  ? '最近一年暂无本地会话用量。'
                  : source === 'gateway'
                    ? '网关用量仅保留 90 天，热力图仅覆盖该窗口。'
                    : codeartsActive
                      ? '暂无 CodeArts 官网用量记录：先在「会话明细」Tab 或趋势空态处同步官方用量。'
                      : '暂无 Trae 官网 token 记录：点击「刷新数据」拉取后展示。'
              }
            />
          </div>
        </>
      )}
    </div>
  );
}
