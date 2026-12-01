import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  BarChart,
  Bar,
  XAxis,
  YAxis,
  ResponsiveContainer,
  Tooltip,
  CartesianGrid,
  Cell,
  LabelList,
  Legend,
} from 'recharts';
import { CheckCircle2, ChevronRight, Circle, RefreshCw, ShieldAlert } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import { Badge, StatCard } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { useIsDark } from '../../lib/useIsDark';
import type { CodeartsAccountView, CodeartsCheckinRecord, CodeartsCreditsResult, CodeartsSettings } from '../../types';

/** 近 30 天签到趋势单日聚合点（与 Trae 概览 CheckinTrendPoint 同构：日期列 + 三态计数） */
interface TrendPoint {
  date: string;
  ok: number;
  already: number;
  failed: number;
}

/** 积分榜单行（Top 榜柱图数据） */
interface TopPoint {
  name: string;
  credits: number;
}

/**
 * codearts-overview 概述（对齐 Trae·概览页功能）：
 * 上方 KPI 四卡（账号总数 / 可用总积分 / 今日获得积分 / 告警提醒）+
 * 近 30 天签到结果堆叠柱图 + 积分榜 Top 榜 + 配置导航。
 * 无 OAuth / 快照 / 环境重置 / 三通道——仅 AK/SK 手工录入。
 */
export default function CodeArtsOverview() {
  const pushToast = useAppStore((s) => s.pushToast);
  const setView = useAppStore((s) => s.setView);
  const isDark = useIsDark();
  const [accounts, setAccounts] = useState<CodeartsAccountView[]>([]);
  const [credits, setCredits] = useState<CodeartsCreditsResult | null>(null);
  const [records, setRecords] = useState<CodeartsCheckinRecord[]>([]);
  // CodeArts 设置（配置导航「开启每日自动签到」完成判定用）
  const [settings, setSettings] = useState<CodeartsSettings | null>(null);
  // 配置导航当前执行步骤（防连点 + 「处理中…」反馈）
  const [busyStep, setBusyStep] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      const [accs, cr, recs, st] = await Promise.all([
        api.codearts.accountsList().catch(() => [] as CodeartsAccountView[]),
        // fresh=true 对齐 Trae·概览刷新口径（强制实时查询，跳过 10min 结果缓存）
        api.codearts.creditsFetch(undefined, true).then(
          (r) => ({ ok: true as const, r }),
          (err: unknown) => ({ ok: false as const, err }),
        ),
        api.codearts.checkinResults(30).catch(() => [] as CodeartsCheckinRecord[]),
        api.codearts.settingsGet().catch(() => null),
      ]);
      setAccounts(accs);
      if (cr.ok) setCredits(cr.r);
      else pushToast('error', `积分查询失败：${String(cr.err)}`);
      setRecords(recs);
      if (st) setSettings(st);
    } catch (err) {
      pushToast('error', `CodeArts 概述刷新失败：${String(err)}`);
    } finally {
      setRefreshing(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const total = accounts.length;
  const totalBalance =
    credits && credits.accounts.length > 0
      ? credits.accounts.reduce((s, a) => s + (a.total ?? 0), 0)
      : credits?.total_balance ?? null;

  // 今日获得积分 / 今日已签数：按账号去重（一账号一天多次签到只计 1 次；
  // 同账号同日多条记录取优先级最高状态 success > already > fail）
  const dedupedRecords = useMemo<CodeartsCheckinRecord[]>(() => {
    const best = new Map<string, CodeartsCheckinRecord>();
    const rank = (st: string) => (st === 'success' ? 3 : st === 'already' ? 2 : st === 'fail' ? 1 : 0);
    for (const r of records) {
      if (!r.user_id) continue;
      const key = `${r.date}|${r.user_id}`;
      const prev = best.get(key);
      if (!prev || rank(r.status) > rank(prev.status)) best.set(key, r);
    }
    return [...best.values()];
  }, [records]);

  const todayKey = new Date().toLocaleDateString('sv-SE'); // 本地时区 YYYY-MM-DD（records.date 同格式）
  const todayReward = useMemo(
    () =>
      dedupedRecords
        .filter((r) => r.date === todayKey)
        .reduce((s, r) => s + (r.reward ?? 0), 0),
    [dedupedRecords, todayKey],
  );
  const todaySignedCount = dedupedRecords.filter((r) => r.date === todayKey && r.status !== 'fail').length;

  // 告警提醒：需重登账号数（OAuth 凭据永久失效）+ 积分查询失败账号数
  const reloginWarned = accounts.filter((a) => a.needs_relogin).length;
  const creditFailed = credits ? credits.accounts.filter((a) => !a.ok).length : 0;
  const alertCount = reloginWarned + creditFailed;

  // 近 30 天签到结果：按日期 × 账号去重后聚合 success/already/fail 三态计数
  // （账号级别统计：一个账号当天签到多次只记 1 次，取优先级最高状态）
  const trends = useMemo<TrendPoint[]>(() => {
    const byDate = new Map<string, TrendPoint>();
    for (const r of dedupedRecords) {
      let point = byDate.get(r.date);
      if (!point) {
        point = { date: r.date, ok: 0, already: 0, failed: 0 };
        byDate.set(r.date, point);
      }
      if (r.status === 'success') point.ok += 1;
      else if (r.status === 'already') point.already += 1;
      else if (r.status === 'fail') point.failed += 1;
    }
    // 补齐近 30 天连续日期轴（无记录日为 0，图表与 Trae 概览一致空档不跳轴）
    const out: TrendPoint[] = [];
    const now = new Date();
    for (let i = 29; i >= 0; i--) {
      const d = new Date(now);
      d.setDate(now.getDate() - i);
      const key = d.toLocaleDateString('sv-SE');
      out.push(byDate.get(key) ?? { date: key, ok: 0, already: 0, failed: 0 });
    }
    return out;
  }, [dedupedRecords]);

  // 积分榜 Top 榜：按单账号积分降序取前 10（credits_fetch 实时数据优先，账号名兜底）
  const top = useMemo<TopPoint[]>(() => {
    if (!credits || credits.accounts.length === 0) return [];
    const nameById = new Map(accounts.map((a) => [a.id, a.name]));
    return credits.accounts
      .filter((a) => a.ok && (a.total ?? 0) > 0)
      .sort((a, b) => (b.total ?? 0) - (a.total ?? 0))
      .slice(0, 10)
      .map((a) => ({ name: nameById.get(a.user_id) ?? a.name ?? a.user_id, credits: a.total ?? 0 }));
  }, [credits, accounts]);

  const fmt = (v: number) => v.toLocaleString('zh-CN', { maximumFractionDigits: 2 });

  // 积分榜悬浮提示：账号名 + 积分
  const TopTooltip = ({
    active,
    payload,
  }: {
    active?: boolean;
    payload?: { payload: TopPoint }[];
  }) => {
    if (!active || !payload?.length) return null;
    const p = payload[0].payload;
    return (
      <div
        style={{
          fontSize: 12,
          borderRadius: 10,
          border: `1px solid ${isDark ? '#3f3f46' : '#e2e8f0'}`,
          background: isDark ? '#18181b' : '#fff',
          color: isDark ? '#e4e4e7' : '#1e293b',
          boxShadow: '0 6px 16px rgba(0,0,0,0.1)',
          padding: '8px 12px',
        }}
      >
        <div className="font-medium">{p.name}</div>
        <div>积分：{fmt(p.credits)}</div>
      </div>
    );
  };

  // 配置导航步骤（对齐 Trae·概览 SetupGuide：编号 + 完成态 + 行内操作；按 CodeArts
  // 实际流程裁剪——无证书/代理步骤：AK/SK 走 API 直连，凭证有效性以积分查询成功为准）
  const steps = [
    {
      key: 'account',
      title: '添加 CodeArts 账号',
      desc: '录入 AK/SK 或浏览器 OAuth 登录，至少添加一个账号才能签到。',
      done: total > 0,
      actionLabel: '去添加',
      run: () => setView('codearts-accounts'),
    },
    {
      key: 'credits',
      title: '查询积分验证凭证',
      desc: '积分查询成功即代表凭证有效，可用总积分实时同步到上方 KPI。',
      done: (credits?.accounts ?? []).some((a) => a.ok),
      actionLabel: '立即查询',
      run: () => refresh(),
    },
    {
      key: 'checkin',
      title: '完成首次签到',
      desc: '验证签到链路是否跑通，签到成功后积分自动累计。',
      done: todaySignedCount > 0,
      actionLabel: '去签到',
      run: () => setView('codearts-checkin'),
    },
    {
      key: 'auto',
      title: '开启每日自动签到',
      desc: '配置签到时刻与调度，应用内置调度器到点自动执行签到。',
      done: settings != null && settings.auto_checkin !== false,
      actionLabel: '去设置',
      run: () => setView('codearts-settings'),
    },
  ];
  const completedSteps = steps.filter((s) => s.done).length;
  const allDone = completedSteps === steps.length;

  const runStep = async (s: (typeof steps)[number]) => {
    if (s.done || busyStep) return;
    setBusyStep(s.key);
    try {
      await s.run();
    } finally {
      setBusyStep(null);
    }
  };

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="CodeArts · 概述"
        desc="华为云码道（国内站）运行总览 · 账号 / 积分 / 告警提醒 · 签到趋势与积分榜"
        actions={
          <button onClick={() => void refresh()} className="btn-outline" disabled={refreshing}>
            <RefreshCw size={15} className={refreshing ? 'animate-spin' : ''} /> 刷新
          </button>
        }
      />

      {/* 上方 KPI 四卡（对齐 Trae·概览） */}
      <div className="grid grid-cols-2 gap-3 md:grid-cols-4">
        <StatCard label="账号总数" value={total} hint={`今日已签 ${todaySignedCount}`} tone="brand" />
        <StatCard
          label="可用总积分"
          value={totalBalance != null ? fmt(totalBalance) : '—'}
          hint={credits ? (credits.cached ? '来自积分查询缓存' : '实时查询') : '导入 AK/SK 后自动查询'}
          tone="amber"
        />
        <StatCard
          label="今日获得积分"
          value={fmt(todayReward)}
          hint={todaySignedCount > 0 ? `今日签到 ${todaySignedCount} 次` : '今日暂无签到记录'}
          tone="violet"
        />
        <StatCard
          label="告警提醒"
          value={alertCount}
          hint={`需重新登录 ${reloginWarned} · 积分查询失败 ${creditFailed}`}
          tone={alertCount > 0 ? 'red' : 'slate'}
        />
      </div>

      {/* 近 30 天签到结果趋势（对齐 Trae 概览：按日汇总成功/已签/失败） */}
      <div className="mt-5 card p-5">
        <div className="mb-4 flex items-center justify-between">
          <h3 className="font-medium">近 30 天签到结果</h3>
          <span className="text-xs text-slate-400">按日汇总 · 成功 / 已签 / 失败</span>
        </div>
        {records.length === 0 ? (
          <div className="flex h-40 items-center justify-center text-sm text-slate-400">
            暂无签到记录，完成一次签到后这里会显示趋势。
          </div>
        ) : (
          <div className="h-64">
            <ResponsiveContainer>
              <BarChart data={trends} margin={{ top: 8, right: 16, left: 0, bottom: 4 }} barCategoryGap="24%">
                <CartesianGrid strokeDasharray="3 3" stroke={isDark ? '#3f3f46' : '#e2e8f0'} opacity={0.25} vertical={false} />
                <XAxis
                  dataKey="date"
                  tickFormatter={(v: string) => v.slice(5)}
                  tick={{ fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' }}
                  axisLine={{ stroke: isDark ? '#3f3f46' : '#e2e8f0' }}
                  tickLine={false}
                />
                <YAxis allowDecimals={false} tick={{ fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' }} axisLine={false} tickLine={false} width={36} />
                <Tooltip
                  cursor={{ fill: isDark ? 'rgba(255,255,255,0.05)' : 'rgba(0,0,0,0.03)' }}
                  contentStyle={{
                    fontSize: 12,
                    borderRadius: 10,
                    border: `1px solid ${isDark ? '#3f3f46' : '#e2e8f0'}`,
                    background: isDark ? '#18181b' : '#fff',
                    color: isDark ? '#e4e4e7' : '#1e293b',
                    boxShadow: '0 6px 16px rgba(0,0,0,0.1)',
                    padding: '8px 12px',
                  }}
                />
                <Legend wrapperStyle={{ fontSize: 12 }} />
                <Bar dataKey="ok" name="成功" stackId="trend" fill="#10b981" maxBarSize={28} />
                <Bar dataKey="already" name="已签" stackId="trend" fill="#0ea5e9" maxBarSize={28} />
                <Bar dataKey="failed" name="失败" stackId="trend" fill="#f43f5e" maxBarSize={28} radius={[4, 4, 0, 0]} />
              </BarChart>
            </ResponsiveContainer>
          </div>
        )}
      </div>

      {/* 积分榜 Top 榜（按单账号积分排序，Top1-3 强调色；无数据保留卡片空态，不整块隐藏） */}
      <div className="mt-5 card p-5">
        <div className="mb-4 flex items-center justify-between">
          <div className="flex items-center gap-2">
            <h3 className="font-medium">积分榜 Top 榜</h3>
            {top.length > 0 && (
              <span className="rounded-full bg-zinc-100 px-2 py-0.5 text-xs font-medium text-zinc-500 dark:bg-zinc-800 dark:text-zinc-400">
                Top {top.length}
              </span>
            )}
          </div>
          <span className="text-xs text-slate-400">按可用积分排序</span>
        </div>
        {top.length === 0 ? (
          <div className="flex h-40 items-center justify-center px-6 text-center text-sm text-slate-400">
            暂无积分数据：添加账号并完成积分查询后，这里按单账号积分排名展示 Top 榜。
          </div>
        ) : (
          <div className="h-72">
            <ResponsiveContainer>
              <BarChart data={top} margin={{ top: 24, right: 16, left: 0, bottom: 4 }} barCategoryGap="36%">
                <CartesianGrid strokeDasharray="3 3" stroke={isDark ? '#3f3f46' : '#e2e8f0'} opacity={0.25} vertical={false} />
                <XAxis
                  dataKey="name"
                  tick={{ fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' }}
                  interval={0}
                  angle={-20}
                  textAnchor="end"
                  height={52}
                  axisLine={{ stroke: isDark ? '#3f3f46' : '#e2e8f0' }}
                  tickLine={false}
                />
                <YAxis tick={{ fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' }} axisLine={false} tickLine={false} width={48} />
                <Tooltip
                  cursor={{ fill: isDark ? 'rgba(255,255,255,0.05)' : 'rgba(0,0,0,0.03)' }}
                  content={<TopTooltip />}
                />
                <Bar dataKey="credits" radius={[8, 8, 0, 0]} maxBarSize={44}>
                  {top.map((_, i) => {
                    // Top 1-3 使用强调色，其余渐淡；暗色模式下反转明度
                    const colors = isDark
                      ? ['#fafafa', '#e4e4e7', '#d4d4d8']
                      : ['#27272a', '#3f3f46', '#52525b'];
                    const fill = i < 3 ? colors[i] : isDark
                      ? `rgba(212,212,216,${Math.max(0.35, 0.6 - (i - 3) * 0.05).toFixed(2)})`
                      : `rgba(82,82,91,${Math.max(0.35, 0.6 - (i - 3) * 0.05).toFixed(2)})`;
                    return <Cell key={i} fill={fill} />;
                  })}
                  <LabelList
                    dataKey="credits"
                    position="top"
                    formatter={(v: number) => (v >= 1000 ? `${(v / 1000).toFixed(1)}k` : v.toFixed(0))}
                    style={{ fontSize: 10, fill: isDark ? '#a1a1aa' : '#94a3b8', fontWeight: 500 }}
                  />
                </Bar>
              </BarChart>
            </ResponsiveContainer>
          </div>
        )}
      </div>

      {/* 配置导航（对齐 Trae·概览 SetupGuide 布局：编号步骤 + 完成态 + 行内操作） */}
      <div className="card mt-5 overflow-hidden">
        <div className="flex items-center justify-between border-b border-slate-100 px-4 py-3 dark:border-zinc-800">
          <div>
            <h3 className="font-medium">配置导航</h3>
            <p className="text-xs text-slate-500">按步骤完成初始化，已完成的步骤无需重复处理。</p>
          </div>
          <Badge tone={allDone ? 'green' : 'amber'}>
            {completedSteps}/{steps.length} 已完成
          </Badge>
        </div>
        <ol className="divide-y divide-slate-100 dark:divide-slate-800">
          {steps.map((step, i) => (
            <li key={step.key} className="flex items-center gap-3 px-4 py-3">
              <div className={step.done ? 'text-emerald-500' : 'text-slate-300 dark:text-zinc-600'}>
                {step.done ? <CheckCircle2 size={20} /> : <Circle size={20} />}
              </div>
              <div className="min-w-0 flex-1">
                <div className="text-sm font-medium text-slate-800 dark:text-zinc-100">
                  {i + 1}. {step.title}
                </div>
                <div className="text-xs text-slate-500">{step.desc}</div>
              </div>
              {step.done ? (
                <span className="shrink-0 rounded-full bg-emerald-50 px-2.5 py-1 text-xs font-medium text-emerald-600 dark:bg-emerald-500/15 dark:text-emerald-400">
                  已完成
                </span>
              ) : (
                <button onClick={() => void runStep(step)} disabled={busyStep === step.key} className="btn-outline shrink-0">
                  {busyStep === step.key ? '处理中…' : step.actionLabel}
                  <ChevronRight size={14} />
                </button>
              )}
            </li>
          ))}
        </ol>
        {allDone && (
          <div className="border-t border-slate-100 bg-emerald-50/60 px-4 py-3 text-sm text-emerald-700 dark:border-zinc-800 dark:bg-emerald-500/10 dark:text-emerald-300">
            🎉 全部配置已完成，每日自动签到将按计划执行。
          </div>
        )}
      </div>

      {/* 告警提醒明细（需重登账号，引导重新授权） */}
      {reloginWarned > 0 && (
        <div className="mt-5 card p-5">
          <div className="flex items-center gap-2">
            <ShieldAlert size={16} className="text-amber-500" />
            <span className="text-sm font-medium">需要重新登录的账号</span>
          </div>
          <p className="mt-2 text-xs text-slate-400">
            以下账号凭据自动续期失败，请到账号管理页点「重登」重新授权恢复（覆盖本地凭据并清除失效标记，按华为云账号识别，不会产生重复账号）。
          </p>
          <div className="mt-2 flex flex-wrap gap-2">
            {accounts
              .filter((a) => a.needs_relogin)
              .map((a) => (
                <span
                  key={a.id}
                  className="rounded-full bg-amber-50 px-2.5 py-1 text-xs text-amber-700 dark:bg-amber-950/40 dark:text-amber-300"
                >
                  {a.name}
                  {a.relogin_reason ? ` · ${a.relogin_reason}` : ''}
                </span>
              ))}
          </div>
        </div>
      )}
    </div>
  );
}
