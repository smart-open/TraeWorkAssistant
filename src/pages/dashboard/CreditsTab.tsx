import { useEffect, useMemo, useState } from 'react';
import { Line, XAxis, YAxis, ComposedChart, ResponsiveContainer, Tooltip, CartesianGrid } from 'recharts';
import { Coins } from 'lucide-react';
import ChartFilterBar, { SOURCE_LABELS, type BoardSource } from '../../components/ChartFilterBar';
import ActivityHeatmap from '../../components/charts/ActivityHeatmap';
import ModelTrendChart from '../../components/charts/ModelTrendChart';
import { Badge, EmptyState, StatCard } from '../../components/ui';
import { useDateRange } from '../../hooks/useDateRange';
import { useIsDark } from '../../lib/useIsDark';
import { fmtCredits } from '../../lib/format';
import type {
  CodeartsCheckinRecord,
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
import type { PlatformScope } from './KpiRow';
import type { GatewayDays } from './TokensTab';
import {
  codeartsEarnedByDate,
  codeartsEarnedByDateFiltered,
  codeartsSnapshotsToPoints,
  codeartsUsageDailyToPoints,
  mergeEarned,
  qoderEarnedByDate,
  qoderEarnedByDateFiltered,
  qoderSnapshotsToPoints,
  traeEarnedByDate,
  traeEarnedByDateFiltered,
  traeUsageToPoints,
  wbCheckinEarnedByDate,
  wbEarnedByDateFiltered,
  wbFallbackToPoints,
  wbOfficialAllToPoints,
  wbSnapshotEarnedByDate,
} from './adapters';
import { buildModelTrend } from './modelTrend';

/**
 * 积分统计 Tab（credits-dashboard-plan.md §3.1/§5.1）：
 * ① 总积分统计卡（区间总获得/区间总消耗/净获得）② 积分趋势图 ③ 各模型消耗趋势（issue #160）④ 年度活动热力图。
 * 三源口径（§8 页面内诚实标注，不做静默合并）：
 * 官网 = Trae usage_history（365 天，日×模型）+ Buddy usage_official（31 天，日合计；无按日模型明细，各模型趋势走空态）；
 * 本地 = WB 快照差分（365 天，日合计）+ Qoder 快照差分（365 天，日合计；官网无按日明细）；
 * API 网关 = Trae/Buddy 池 usage_stats（90 天，请求数口径——api_usage 仅记 tokens 不记积分扣减，§3.1 决策）+
 * Qoder 池（90 天，积分测量口径——网关从上游 usage.credits 提取实测值，issue #82 T2，仅覆盖走网关流量）。
 */

const tooltipStyle = (isDark: boolean) => ({
  fontSize: 12,
  borderRadius: 10,
  border: `1px solid ${isDark ? '#3f3f46' : '#e2e8f0'}`,
  background: isDark ? '#18181b' : '#fff',
  color: isDark ? '#e4e4e7' : '#1e293b',
  boxShadow: '0 6px 16px rgba(0,0,0,0.1)',
  padding: '8px 12px',
} as const);

export default function CreditsTab({
  scope,
  source,
  usage,
  creditsDaily,
  wbOfficial,
  wbFallback,
  wbSnapshots,
  wbCheckin,
  qoderSnapshots,
  qoderCheckin,
  codeartsSnapshots,
  codeartsCheckin,
  codeartsUsageRows,
  gateway,
  uidSet,
}: {
  scope: PlatformScope;
  /** 激活数据源（源切换控件在页面第二层分类，Dashboard 承载） */
  source: BoardSource;
  /** Trae 官网消耗明细（usage_history_fetch） */
  usage: UsageHistoryResult | null;
  /** Trae 每日积分快照（获得积分口径） */
  creditsDaily: CreditsDailySnapshot[];
  /** Buddy 官网用量聚合（31 天） */
  wbOfficial: WbUsageOfficialAll | null;
  /** Buddy 快照差分回退（365 天） */
  wbFallback: WbUsageFallback | null;
  /** Buddy 积分快照时序（方案 B：earned 优先口径） */
  wbSnapshots: WbCreditsSnapshot[];
  /** Buddy 签到日志（90 天，方案 A 回退口径） */
  wbCheckin: WbCheckinRecord[];
  /** Qoder 积分快照时序（本地源消耗差分 + earned 获得口径） */
  qoderSnapshots: QoderCreditsSnapshot[];
  /** Qoder 签到日志（账号筛选时 earned 按 uid 过滤 reward；与全局快照 earned 同源） */
  qoderCheckin: QoderCheckinRecord[];
  /** CodeArts 积分快照时序（本地源消耗差分；官方每日用量已落库，官方源为消耗首选） */
  codeartsSnapshots: CodeartsCreditsSnapshot[];
  /** CodeArts 签到日志（90 天，逐笔领取落库行 = 官方「获取明细」逐积分包获取时间同源；获得积分按此计，与 KPI 今日新增同口径） */
  codeartsCheckin: CodeartsCheckinRecord[];
  /** CodeArts 官网每日用量明细行（官方源；天×账号×模型落库聚合，纯缓存零网络） */
  codeartsUsageRows: CodeartsUsageDailyRow[] | null;
  /** API 网关 Trae/Buddy 池用量（90 天；网关源数据源） */
  gateway: GatewayDays | null;
  /** 分组∩账号筛选生效 uid 集（null = 不限；issue #82 问题4-1：获得积分 KPI 跟随筛选） */
  uidSet: Set<string> | null;
}) {
  const isDark = useIsDark();
  const { range, setRange, startStr, todayStr, dateList } = useDateRange('7d');
  const [modelFilter, setModelFilter] = useState('');
  // 切源时清空模型筛选：旧源的模型在新源列表中不存在，残留会让趋势静默归零（审查修复）
  useEffect(() => setModelFilter(''), [source]);

  const traeActive = scope === 'trae';
  const buddyActive = scope === 'buddy';
  const qoderActive = scope === 'qoder';
  const codeartsActive = scope === 'codearts';
  // 本地自然日 ISO 字符串可直接比较；作为 memo 依赖以 startStr/todayStr 表达
  const inRange = (date: string) => date >= startStr && date <= todayStr;
  const isGateway = source === 'gateway';
  // Qoder 网关源 = 积分测量口径（issue #82 T2.4）：网关从上游 usage.credits 提取实测值，
  // 含模型粒度（DayStats.model_credits）；Trae/Buddy 网关仍为请求数口径（api_usage 不记积分扣减）
  const isGatewayCredits = isGateway && qoderActive;

  // ---- 各源 → BoardPoint ----
  const traePoints = useMemo(() => (source === 'official' ? traeUsageToPoints(usage) : []), [source, usage]);
  const buddyPoints = useMemo(
    () => (source === 'official' ? wbOfficialAllToPoints(wbOfficial) : wbFallbackToPoints(wbFallback)),
    [source, wbOfficial, wbFallback],
  );
  // Qoder 本地快照差分（官网无按日明细，本地为唯一消耗来源；快照无模型粒度）
  const qoderPoints = useMemo(
    () => (qoderActive && source === 'local' ? qoderSnapshotsToPoints(qoderSnapshots) : []),
    [qoderActive, source, qoderSnapshots],
  );
  // CodeArts 本地快照差分（官方源缺数据时的回退口径；快照无模型粒度）
  const codeartsPoints = useMemo(
    () => (codeartsActive && source === 'local' ? codeartsSnapshotsToPoints(codeartsSnapshots) : []),
    [codeartsActive, source, codeartsSnapshots],
  );
  // CodeArts 官方源：官网每日用量落库行（天×账号×模型）→ 日粒度 points（credits/tokens/模型明细齐备）
  const codeartsOfficialPoints = useMemo(
    () => (codeartsActive && source === 'official' ? codeartsUsageDailyToPoints(codeartsUsageRows) : []),
    [codeartsActive, source, codeartsUsageRows],
  );

  // ---- 模型清单（官网源 Trae 粒度 / 网关源模型计数；按累计降序）----
  const allModels = useMemo(() => {
    if (source === 'official' && traeActive) {
      const totals = new Map<string, number>();
      for (const p of traePoints) {
        for (const [model, m] of Object.entries(p.models)) {
          totals.set(model, (totals.get(model) ?? 0) + (m.credits ?? 0));
        }
      }
      return [...totals.entries()].sort((x, y) => y[1] - x[1]).map(([m]) => m);
    }
    // CodeArts 官方源模型清单（官网每日用量含 model 字段，按累计积分降序）
    if (source === 'official' && codeartsActive) {
      const totals = new Map<string, number>();
      for (const p of codeartsOfficialPoints) {
        for (const [model, m] of Object.entries(p.models)) {
          totals.set(model, (totals.get(model) ?? 0) + (m.credits ?? 0));
        }
      }
      return [...totals.entries()].sort((x, y) => y[1] - x[1]).map(([m]) => m);
    }
    if (source === 'gateway') {
      const pools = scope === 'trae' ? (gateway?.trae ?? []) : scope === 'buddy' ? (gateway?.buddy ?? []) : (gateway?.qoder ?? []);
      // Qoder 网关积分口径：按测量积分排序模型清单；其余池按请求数
      return [...new Set(pools.flatMap((d) => (isGatewayCredits ? d.models.filter((m) => m.credits > 0) : d.models).map((m) => m.name)))].sort();
    }
    return [];
  }, [source, traeActive, traePoints, codeartsActive, codeartsOfficialPoints, gateway, scope, isGatewayCredits]);

  // ---- 范围 × 模型 × 平台 聚合 ----
  const agg = useMemo(() => {
    const consumeByDate = new Map<string, number>();
    const earnedByDate = new Map<string, number>();
    let sessions = 0;
    let requests = 0;
    let okRequests = 0;
    let errRequests = 0;
    // Trae 账号筛选时，老快照行无 accounts 明细被跳过的天数（KPI hint 如实标注）
    let earnedSkippedDates = 0;
    const addConsume = (date: string, v: number) => {
      consumeByDate.set(date, (consumeByDate.get(date) ?? 0) + v);
    };
    // 各模型消耗趋势（issue #160）：模型 → 日期 → 数值（仅日×模型粒度可用的源累积）
    const modelByDate = new Map<string, Map<string, number>>();
    const addModelDay = (date: string, model: string, v: number) => {
      let m = modelByDate.get(model);
      if (!m) {
        m = new Map();
        modelByDate.set(model, m);
      }
      m.set(date, (m.get(date) ?? 0) + v);
    };
    if (isGateway) {
      // 网关源。Qoder = 积分测量口径（issue #82 T2.4：上游 usage.credits 实测值，
      // 上游未下发 usage 的请求不计入，模型粒度可用）；
      // Trae/Buddy = 请求数口径（api_usage 仅记 tokens，不估算积分，§3.1 决策落地）
      const pools = scope === 'trae' ? (gateway?.trae ?? []) : scope === 'buddy' ? (gateway?.buddy ?? []) : (gateway?.qoder ?? []);
      for (const day of pools) {
        if (!inRange(day.date)) continue;
        sessions += day.total_requests;
        // 模型筛选时趋势/总量/成功/失败均按匹配模型过滤（口径一致）
        const matched = modelFilter ? day.models.filter((m) => m.name === modelFilter) : null;
        const dayConsume = isGatewayCredits
          ? matched
            ? matched.reduce((s, m) => s + m.credits, 0)
            : day.credits
          : matched
            ? matched.reduce((s, m) => s + m.requests, 0)
            : day.total_requests;
        okRequests += matched
          ? matched.reduce((s, m) => s + m.ok, 0)
          : day.ok;
        errRequests += matched
          ? matched.reduce((s, m) => s + m.errors, 0)
          : day.errors;
        addConsume(day.date, dayConsume);
        requests += dayConsume;
        for (const m of day.models) {
          // 趋势图恒为全模型（issue #160 替换排行；模型筛选仅作用于上方消耗合计线/KPI）
          const v = isGatewayCredits ? m.credits : m.requests;
          addModelDay(day.date, m.name, v);
        }
      }
    } else {
      // Trae 官网源：日 × 模型粒度（模型筛选仅作用于消耗合计线）
      if (traeActive && source === 'official') {
        for (const p of traePoints) {
          if (!inRange(p.date)) continue;
          sessions += p.calls ?? 0;
          addConsume(p.date, modelFilter ? (p.models[modelFilter]?.credits ?? 0) : (p.credits ?? 0));
          for (const [model, m] of Object.entries(p.models)) {
            addModelDay(p.date, model, m.credits ?? 0);
          }
        }
      }
      // Buddy：仅日合计（官网 31 天零填充 / 本地快照差分）；模型筛选时不计入消耗合计，保持口径诚实
      if (buddyActive && !modelFilter) {
        for (const p of buddyPoints) {
          if (!inRange(p.date)) continue;
          addConsume(p.date, p.credits ?? 0);
        }
      }
      // 获得积分（与消耗同源：仅官网源计 Trae 快照 earned；本地/网关源无 Trae 获得数据，避免净消耗系统性偏负）
      // issue #82 问题4-1：uidSet 非空时按账号维度取值（Trae 快照 accounts 明细 /
      // Buddy 逐账号余额差分+签到 / Qoder 签到 reward 过滤），不再返回全局合并值
      if (traeActive && source === 'official') {
        if (uidSet) {
          const r = traeEarnedByDateFiltered(creditsDaily, uidSet);
          earnedSkippedDates = r.skippedDates;
          for (const [d, v] of r.byDate) {
            if (inRange(d)) consumeEarned(d, v);
          }
        } else {
          for (const [d, v] of traeEarnedByDate(creditsDaily)) {
            if (inRange(d)) consumeEarned(d, v);
          }
        }
      }
      // Buddy 获得（方案 B 快照 earned 优先，缺失日回退方案 A 签到）
      if (buddyActive) {
        const earned = uidSet
          ? wbEarnedByDateFiltered(wbSnapshots, wbCheckin, uidSet)
          : mergeEarned(wbCheckinEarnedByDate(wbCheckin), wbSnapshotEarnedByDate(wbSnapshots));
        for (const [d, v] of earned) {
          if (inRange(d)) consumeEarned(d, v);
        }
      }
      // Qoder 消耗：本地快照差分日合计（官网无按日明细；模型筛选时不计入，保持口径诚实）
      if (qoderActive && source === 'local' && !modelFilter) {
        for (const p of qoderPoints) {
          if (!inRange(p.date)) continue;
          addConsume(p.date, p.credits ?? 0);
        }
      }
      // Qoder 获得（快照 earned = 当日签到奖励合计；与 KPI 今日新增同源）
      if (qoderActive) {
        const earned = uidSet ? qoderEarnedByDateFiltered(qoderCheckin, uidSet) : qoderEarnedByDate(qoderSnapshots);
        for (const [d, v] of earned) {
          if (inRange(d)) consumeEarned(d, v);
        }
      }
      // CodeArts 消耗：本地快照差分日合计（官方源缺数据时的回退口径；模型筛选时不计入，保持口径诚实）
      if (codeartsActive && source === 'local' && !modelFilter) {
        for (const p of codeartsPoints) {
          if (!inRange(p.date)) continue;
          addConsume(p.date, p.credits ?? 0);
        }
      }
      // CodeArts 官方消耗：官网每日用量（天×模型，模型筛选仅作用于消耗合计线；sessions 计调用行数）
      if (codeartsActive && source === 'official') {
        for (const p of codeartsOfficialPoints) {
          if (!inRange(p.date)) continue;
          sessions += p.calls ?? 0;
          addConsume(p.date, modelFilter ? (p.models[modelFilter]?.credits ?? 0) : (p.credits ?? 0));
          // 各模型消耗趋势（恒为全模型，不随模型筛选联动）
          for (const [model, m] of Object.entries(p.models)) {
            addModelDay(p.date, model, m.credits ?? 0);
          }
        }
      }
      // CodeArts 获得：签到逐笔领取落库行（date × reward 合计，与 Dashboard KPI
      // 今日新增同源口径）。修复前按快照 earned 恒 0（「无签到体系」是错误前提，
      // CodeArts 有每日签到最高 1000 积分）→ 趋势图「获得」曲线恒空；uidSet 过滤
      // 对齐 Qoder D3 口径（按 user_id 过滤 reward）。当日无签到记录时回退快照
      // earned（恒 0 如实展示，不做合成）。按 reward 求和、不过滤 status：
      // fail 行可能携带部分已到账 reward（单账号多活动部分领取成功），过滤会少计
      // 且与 Dashboard KPI 口径不一致。
      if (codeartsActive) {
        const checkinEarned = new Map<string, number>();
        for (const r of codeartsCheckin) {
          if (uidSet && !uidSet.has(r.user_id)) continue;
          checkinEarned.set(r.date, (checkinEarned.get(r.date) ?? 0) + (r.reward ?? 0));
        }
        // 回退判定按「筛选区间内是否命中」而非全窗口 90 天去重结果——此前签到记录
        // 全部落在区间外时 checkinEarned.size > 0 仍为真，区间内 earned 恒空且不回退
        // 快照 earned，与「当日无签到记录时回退快照」注释意图不符
        const rangeEarned = [...checkinEarned.entries()].filter(([d]) => inRange(d));
        if (rangeEarned.length > 0) {
          for (const [d, v] of rangeEarned) {
            consumeEarned(d, v);
          }
        } else {
          const earned = uidSet
            ? codeartsEarnedByDateFiltered(codeartsSnapshots, uidSet)
            : codeartsEarnedByDate(codeartsSnapshots);
          for (const [d, v] of earned) {
            if (inRange(d)) consumeEarned(d, v);
          }
        }
      }
    }
    let consumed = 0;
    for (const v of consumeByDate.values()) consumed += v;
    let earned = 0;
    for (const v of earnedByDate.values()) earned += v;
    return { consumeByDate, earnedByDate, modelByDate, consumed, earned, sessions, requests, okRequests, errRequests, earnedSkippedDates };

    function consumeEarned(date: string, v: number) {
      earnedByDate.set(date, (earnedByDate.get(date) ?? 0) + v);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    isGateway, isGatewayCredits, scope, gateway, traeActive, buddyActive, qoderActive, codeartsActive, source, traePoints, buddyPoints, qoderPoints, codeartsPoints, codeartsOfficialPoints,
    modelFilter, creditsDaily, wbCheckin, wbSnapshots, wbOfficial, qoderSnapshots, qoderCheckin, codeartsSnapshots, codeartsCheckin, uidSet, startStr, todayStr,
  ]);

  // ---- 趋势数据（消耗柱 + 获得线；网关源为请求数柱）----
  const trend = useMemo(
    () =>
      dateList.map((date) => ({
        label:
          range === 'year'
            ? `${+date.slice(0, 4)}/${+date.slice(5, 7)}/${+date.slice(8, 10)}`
            : `${+date.slice(5, 7)}/${+date.slice(8, 10)}`,
        consumed: agg.consumeByDate.get(date) ?? null,
        earned: isGateway ? null : (agg.earnedByDate.get(date) ?? null),
      })),
    [dateList, range, agg, isGateway],
  );
  const hasTrend = trend.some((d) => d.consumed != null || d.earned != null);
  const showDots = range === 'today' || range === '7d';
  const consumeLabel = isGateway ? (isGatewayCredits ? '消耗积分（测量）' : '请求数') : '消耗积分';

  // ---- 各模型消耗趋势（issue #160：日 × 模型折线，Top8 + 其他聚合）----
  // 仅日×模型粒度可用的源渲染：官网源 Trae/CodeArts / 网关源；Buddy 官网（仅 31 天全窗口汇总）与
  // 本地源（快照差分无模型明细）走诚实空态。恒为全模型，不随模型筛选联动。
  const hasModelDaily = isGateway || (traeActive && source === 'official') || (codeartsActive && source === 'official');
  const modelTrend = useMemo(
    () => buildModelTrend(agg.modelByDate, dateList, range),
    [agg.modelByDate, dateList, range],
  );
  const modelFmt = isGateway && !isGatewayCredits ? (n: number) => n.toLocaleString('zh-CN') : fmtCredits;
  const modelUnitLabel = isGateway && !isGatewayCredits ? '请求数' : '积分';

  // ---- 年度热力图（全量历史，不受区间/模型筛选影响；按平台维度过滤）----
  const heatValues = useMemo(() => {
    const m = new Map<string, number>();
    if (isGateway) {
      const pools = scope === 'trae' ? (gateway?.trae ?? []) : scope === 'buddy' ? (gateway?.buddy ?? []) : (gateway?.qoder ?? []);
      const pick = (d: (typeof pools)[number]) => (isGatewayCredits ? d.credits : d.total_requests);
      for (const d of pools) m.set(d.date, (m.get(d.date) ?? 0) + pick(d));
      return m;
    }
    const pts = [
      ...(traeActive && source === 'official' ? traePoints : []),
      ...(buddyActive ? buddyPoints : []),
      ...(qoderActive && source === 'local' ? qoderPoints : []),
      ...(codeartsActive && source === 'local' ? codeartsPoints : []),
      ...(codeartsActive && source === 'official' ? codeartsOfficialPoints : []),
    ];
    for (const p of pts) m.set(p.date, (m.get(p.date) ?? 0) + (p.credits ?? 0));
    return m;
  }, [isGateway, isGatewayCredits, scope, gateway, traeActive, buddyActive, qoderActive, codeartsActive, source, traePoints, buddyPoints, qoderPoints, codeartsPoints, codeartsOfficialPoints]);

  // ---- 覆盖窗口标注（§8.1）----
  const coverage = useMemo(() => {
    const parts: string[] = [];
    if (isGateway) {
      parts.push(scope === 'trae' ? 'Trae 池 90 天' : scope === 'buddy' ? 'Buddy 池 90 天' : 'Qoder 池 90 天（测量值）');
    } else {
      if (traeActive && source === 'official') parts.push('Trae 365 天');
      if (buddyActive) {
        parts.push(source === 'official' ? 'Buddy 31 天' : `Buddy 快照 ${wbFallback?.snapshot_days ?? '—'} 天`);
      }
      if (qoderActive) parts.push(`Qoder 快照 ${qoderSnapshots.length} 天`);
      if (codeartsActive) {
        parts.push(
          source === 'official'
            ? `CodeArts 官网用量 ${codeartsOfficialPoints.length} 天`
            : `CodeArts 快照 ${codeartsSnapshots.length} 天`,
        );
      }
    }
    return parts.length > 0 ? `覆盖窗口：${parts.join(' · ')}` : '';
  }, [isGateway, scope, traeActive, buddyActive, qoderActive, codeartsActive, source, wbFallback, qoderSnapshots, codeartsSnapshots, codeartsOfficialPoints]);

  // 源可用性（§8 诚实空态兜底；源禁用说明在页面第二层分类的切换控件上）
  const localUnavailable = source === 'local' && !buddyActive && !qoderActive && !codeartsActive;

  const axisProps = {
    tick: { fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' },
    axisLine: { stroke: isDark ? '#3f3f46' : '#e2e8f0' },
    tickLine: false,
  } as const;

  return (
    <div className="card p-5">
      <ChartFilterBar
        title="积分统计"
        icon={<Coins size={16} className="text-violet-500" />}
        badges={
          <>
            <Badge tone="slate">{SOURCE_LABELS[source]}源</Badge>
            {isGatewayCredits && (
              <Badge
                tone="amber"
                title="网关从上游 usage.credits 提取的实测值（非估算）；仅覆盖走本地网关的流量，直连官方的流量不在内；上游未下发 usage 的请求不计入。"
              >
                口径 = 网关测量值 · 仅覆盖走网关流量
              </Badge>
            )}
            {isGateway && !isGatewayCredits && (
              <Badge tone="amber" title="api_usage 仅记录 tokens，不记录积分扣减；按倍率估算易失真，故以请求数为主要口径（§3.1 决策）。">
                口径 = 请求数（不估算积分）
              </Badge>
            )}
            {wbOfficial?.stale && source === 'official' && buddyActive && (
              <Badge tone="amber" title={wbOfficial.stale_reason || '本次拉取失败，展示历史缓存数据'}>
                Buddy 过期缓存回退
              </Badge>
            )}
            {source === 'local' && buddyActive && wbFallback?.note && (
              <Badge tone="slate" title={wbFallback.note}>消耗为快照差分推导</Badge>
            )}
            {source === 'local' && qoderActive && (
              <Badge
                tone="slate"
                title="消耗为本地快照差分推导（Qoder 官网无按日消耗明细接口）；首日与账号数变动日无差分，不计入。"
              >
                消耗为快照差分推导
              </Badge>
            )}
            {source === 'local' && codeartsActive && (
              <Badge
                tone="slate"
                title="消耗为本地快照差分推导（官方每日用量缺数据时的回退口径）；首日与账号数变动日无差分，不计入。"
              >
                消耗为快照差分推导
              </Badge>
            )}
            {source === 'official' && codeartsActive && (
              <Badge
                tone="slate"
                title="数据来自官网「同步官方用量」（天×账号×模型粒度落库）；未同步或官方无记录的日期不计入，可在「会话明细」Tab 补同步。"
              >
                口径 = 官网每日用量
              </Badge>
            )}
          </>
        }
        sessions={isGateway || (source === 'official' && (traeActive || codeartsActive)) ? agg.sessions : null}
        models={allModels}
        modelFilter={modelFilter}
        onModelFilter={setModelFilter}
        range={range}
        onRange={setRange}
        extra={
          usage && source === 'official' && traeActive ? (
            <span
              className="hidden text-xs text-slate-400 lg:inline"
              title="Trae 消耗明细最近更新时间（接口口径）"
            >
              明细更新于 {new Date(usage.fetched_at * 1000).toLocaleString('zh-CN', { hour12: false })}
            </span>
          ) : undefined
        }
      />

      {localUnavailable ? (
        <EmptyState
          icon={<Coins size={22} />}
          title="本地源无数据"
          hint="本地源 = WorkBuddy / Qoder / CodeArts 客户端会话快照差分；Trae 无本地源，切「官网」查看 Trae 消耗明细。"
        />
      ) : (
        <>
          {/* ① 统计卡：网关源 = 请求数/成功/失败；官网/本地源 = 区间总消耗/总获得/净消耗 */}
          <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
            {isGateway ? (
              <>
                {isGatewayCredits ? (
                  <StatCard
                    label="区间总消耗"
                    value={fmtCredits(agg.requests)}
                    hint={`网关测量值（90 天保留窗口）${modelFilter ? ` · 已筛选 ${modelFilter}` : ''}`}
                    tone="amber"
                  />
                ) : (
                  <StatCard
                    label="区间总请求"
                    value={agg.requests.toLocaleString()}
                    hint={`${SOURCE_LABELS[source]}源（90 天保留窗口）${modelFilter ? ` · 已筛选 ${modelFilter}` : ''}`}
                    tone="amber"
                  />
                )}
                <StatCard
                  label="成功请求"
                  value={agg.okRequests.toLocaleString()}
                  hint={modelFilter ? '已按模型筛选' : '口径 = 请求数'}
                  tone="green"
                />
                <StatCard
                  label="失败请求"
                  value={agg.errRequests.toLocaleString()}
                  hint={modelFilter ? '已按模型筛选' : '超时/上游错误计入'}
                  tone="red"
                />
              </>
            ) : (
              <>
                <StatCard
                  label="区间总获得"
                  value={fmtCredits(agg.earned)}
                  hint={[
                    traeActive && source === 'official' ? 'Trae 积分包归日' : null,
                    buddyActive ? 'Buddy 快照 earned（缺失日回退签到口径）' : null,
                    qoderActive ? 'Qoder 快照 earned（签到合计）' : null,
                    codeartsActive ? 'CodeArts 签到逐笔领取落库 · 缺失日回退快照 earned' : null,
                    // issue #82 问题4-1：分组/账号筛选生效时按账号维度取值并标注口径
                    uidSet
                      ? `已按 ${uidSet.size} 个账号筛选` +
                        (traeActive && source === 'official' && agg.earnedSkippedDates > 0
                          ? `（${agg.earnedSkippedDates} 天历史快照无账号明细，未计入）`
                          : '')
                      : null,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                  tone="green"
                />
                <StatCard
                  label="区间总消耗"
                  value={fmtCredits(agg.consumed)}
                  hint={`${SOURCE_LABELS[source]}源${modelFilter ? ` · ${modelFilter}` : ''}${source === 'official' && traeActive ? ` · 会话 ${agg.sessions.toLocaleString()}` : ''}`}
                  tone="amber"
                />
                <StatCard
                  label="净获得"
                  value={fmtCredits(agg.earned - agg.consumed)}
                  hint="获得 − 消耗"
                  tone={agg.earned - agg.consumed >= 0 ? 'green' : 'red'}
                />
              </>
            )}
          </div>

          {/* ② 积分趋势图（消耗柱 + 获得线；网关源仅请求数柱） */}
          <div className="mt-5">
            <div className="mb-2 flex items-center gap-3">
              <h4 className="text-sm font-medium">{isGateway && !isGatewayCredits ? '请求趋势图' : '积分趋势图'}</h4>
              <div className="flex items-center gap-3 text-xs text-slate-400">
                <span className="flex items-center gap-1">
                  <span className="inline-block h-2 w-2 rounded-full" style={{ background: '#f59e0b' }} />
                  {consumeLabel}
                  {modelFilter ? `（${modelFilter}）` : ''}
                </span>
                {!isGateway && (
                  <span className="flex items-center gap-1">
                    <span className="inline-block h-2 w-2 rounded-full" style={{ background: '#22c55e' }} />
                    获得积分
                  </span>
                )}
              </div>
            </div>
            {!hasTrend ? (
              <EmptyState
                icon={<Coins size={22} />}
                title="暂无趋势数据"
                hint={
                  isGateway && !isGatewayCredits
                    ? '网关代理转发产生请求后展示（保留 90 天）。'
                    : isGatewayCredits
                      ? '网关从上游 usage 提取到积分测量值后展示（上游未下发 usage 的请求不计入）。'
                      : qoderActive
                        ? '本地快照出现消耗差分后展示；Qoder 官网无按日明细接口。'
                        : codeartsActive
                          ? source === 'official'
                            ? '尚未同步官网每日用量：在会话明细 Tab 点「同步官方用量」落库后展示（官方「套餐与用量」每日口径）。'
                            : '本地快照出现消耗差分后展示；首日与账号数变动日无差分属正常空态，也可切「官网源」并在会话明细 Tab 补同步。'
                          : '点击右上角「刷新数据」拉取消耗明细；Buddy 官网源仅覆盖近 31 天。'
                }
              />
            ) : (
              <div className="h-56">
                <ResponsiveContainer>
                  <ComposedChart data={trend} margin={{ top: 12, right: 16, left: 0, bottom: 4 }}>
                    <CartesianGrid strokeDasharray="3 3" stroke={isDark ? '#3f3f46' : '#e2e8f0'} opacity={0.25} vertical={false} />
                    <XAxis dataKey="label" {...axisProps} minTickGap={24} />
                    <YAxis {...axisProps} axisLine={false} width={56} />
                    <Tooltip
                      cursor={{ stroke: isDark ? '#52525b' : '#cbd5e1', strokeWidth: 1, strokeDasharray: '3 3' }}
                      contentStyle={tooltipStyle(isDark)}
                      formatter={(v: number, name: string) => [isGateway && !isGatewayCredits ? String(v) : fmtCredits(v), name]}
                    />
                    <Line
                      type="monotone"
                      dataKey="consumed"
                      name={consumeLabel}
                      stroke="#f59e0b"
                      strokeWidth={2}
                      dot={showDots ? { r: 3, fill: '#f59e0b', strokeWidth: 0 } : false}
                      activeDot={{ r: 5 }}
                      connectNulls
                    />
                    {!isGateway && (
                      <Line
                        type="monotone"
                        dataKey="earned"
                        name="获得积分"
                        stroke="#22c55e"
                        strokeWidth={2}
                        dot={showDots ? { r: 3, fill: '#22c55e', strokeWidth: 0 } : false}
                        activeDot={{ r: 5 }}
                        connectNulls
                      />
                    )}
                  </ComposedChart>
                </ResponsiveContainer>
              </div>
            )}
          </div>

          {/* ③ 各模型消耗趋势（issue #160：日 × 模型折线，Top8 + 其他聚合；
              Buddy 官网仅 31 天全窗口汇总、本地快照差分无模型明细 → 诚实空态） */}
          <div className="mt-5 border-t border-slate-100 pt-4 dark:border-zinc-800">
            <div className="mb-2 flex items-center gap-2">
              <h4 className="text-sm font-medium">各模型消耗趋势</h4>
              {hasModelDaily && modelTrend.series.length > 0 && (
                <span className="text-xs text-slate-400">所选区间 · Top8 + 其他 · 口径 = {modelUnitLabel}</span>
              )}
            </div>
            {!hasModelDaily ? (
              <EmptyState
                icon={<Coins size={22} />}
                title="该数据源无按日模型明细"
                hint={
                  source === 'official'
                    ? 'Buddy 官网仅提供 31 天全窗口模型汇总（无按日明细），无法绘制各模型消耗趋势。'
                    : qoderActive
                      ? 'Qoder 快照仅有日合计，无模型明细；官网也未提供消耗明细接口。'
                      : codeartsActive
                        ? 'CodeArts 快照仅有日合计，无模型明细；官方也无按日消耗明细接口。'
                        : '本地源仅有日合计（快照差分），无模型明细；Buddy 官网也无按日模型数据。'
                }
              />
            ) : modelTrend.series.length === 0 ? (
              <EmptyState
                icon={<Coins size={22} />}
                title="暂无模型趋势数据"
                hint={
                  isGateway
                    ? isGatewayCredits
                      ? '该区间暂无积分测量记录：上游下发 usage 后按模型展示实测消耗。'
                      : '该区间暂无网关请求记录。'
                    : '该区间暂无模型粒度消耗记录。'
                }
              />
            ) : (
              <ModelTrendChart rows={modelTrend.rows} series={modelTrend.series} showDots={showDots} fmtValue={modelFmt} />
            )}
          </div>

          {/* ④ 年度活动热力图 */}
          <div className="mt-5 border-t border-slate-100 pt-4 dark:border-zinc-800">
            <div className="mb-2 flex items-center gap-2">
              <h4 className="text-sm font-medium">年度活动热力图</h4>
              {coverage && <span className="text-xs text-slate-400">{coverage}</span>}
            </div>
            <ActivityHeatmap
              values={heatValues}
              unit={isGateway && !isGatewayCredits ? '次请求' : '积分'}
              fmtValue={isGateway && !isGatewayCredits ? (n: number) => n.toLocaleString('zh-CN') : fmtCredits}
              emptyHint={
                isGateway && !isGatewayCredits
                  ? '网关用量仅保留 90 天，热力图仅覆盖该窗口。'
                  : isGatewayCredits
                    ? '网关积分测量仅保留 90 天，热力图仅覆盖该窗口。'
                    : '暂无消耗记录：点击右上角「刷新数据」拉取后展示。'
              }
            />
          </div>
        </>
      )}
    </div>
  );
}
