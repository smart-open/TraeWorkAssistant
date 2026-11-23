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
import { CalendarCheck, KeyRound, RefreshCw, Settings2, ShieldAlert } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import { StatCard } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { useIsDark } from '../../lib/useIsDark';
import type { CodeartsAccountView, CodeartsCheckinRecord, CodeartsCreditsResult } from '../../types';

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
  const [refreshing, setRefreshing] = useState(false);

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      const [accs, cr, recs] = await Promise.all([
        api.codearts.accountsList().catch(() => [] as CodeartsAccountView[]),
        // fresh=true 对齐 Trae·概览刷新口径（强制实时查询，跳过 10min 结果缓存）
        api.codearts.creditsFetch(undefined, true).then(
          (r) => ({ ok: true as const, r }),
          (err: unknown) => ({ ok: false as const, err }),
        ),
        api.codearts.checkinResults(30).catch(() => [] as CodeartsCheckinRecord[]),
      ]);
      setAccounts(accs);
      if (cr.ok) setCredits(cr.r);
      else pushToast('error', `积分查询失败：${String(cr.err)}`);
      setRecords(recs);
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

  // 今日获得积分：checkin_results 中今日 success 记录的 reward 求和（已签/失败无收益）
  const todayKey = new Date().toLocaleDateString('sv-SE'); // 本地时区 YYYY-MM-DD（records.date 同格式）
  const todayReward = useMemo(
    () =>
      records
        .filter((r) => r.date === todayKey && r.status === 'success')
        .reduce((s, r) => s + (r.reward ?? 0), 0),
    [records, todayKey],
  );
  const todaySignedCount = records.filter((r) => r.date === todayKey && r.status !== 'fail').length;

  // 告警提醒：需重登账号数（OAuth 凭据永久失效）+ 积分查询失败账号数
  const reloginWarned = accounts.filter((a) => a.needs_relogin).length;
  const creditFailed = credits ? credits.accounts.filter((a) => !a.ok).length : 0;
  const alertCount = reloginWarned + creditFailed;

  // 近 30 天签到结果：按日期聚合 success/already/fail 三态计数（与 Trae 概览同口径）
  const trends = useMemo<TrendPoint[]>(() => {
    const byDate = new Map<string, TrendPoint>();
    for (const r of records) {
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
  }, [records]);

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

      {/* 积分榜 Top 榜（按单账号积分排序，Top1-3 强调色） */}
      {top.length > 0 && (
        <div className="mt-5 card p-5">
          <div className="mb-4 flex items-center justify-between">
            <div className="flex items-center gap-2">
              <h3 className="font-medium">积分榜 Top 榜</h3>
              <span className="rounded-full bg-zinc-100 px-2 py-0.5 text-xs font-medium text-zinc-500 dark:bg-zinc-800 dark:text-zinc-400">
                Top {top.length}
              </span>
            </div>
            <span className="text-xs text-slate-400">按可用积分排序</span>
          </div>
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
        </div>
      )}

      {/* 配置导航（原快捷操作） */}
      <div className="mt-5 card p-5">
        <h3 className="font-medium">配置导航</h3>
        <p className="mt-1 text-xs text-slate-500">按步骤完成初始化后即可每日自动签到。</p>
        <div className="mt-4 grid gap-3 sm:grid-cols-3">
          <button onClick={() => setView('codearts-accounts')} className="btn-outline justify-start !py-3">
            <KeyRound size={16} /> 录入 AK/SK · 账号管理
          </button>
          <button onClick={() => setView('codearts-checkin')} className="btn-outline justify-start !py-3">
            <CalendarCheck size={16} /> 前往每日签到
          </button>
          <button onClick={() => setView('codearts-settings')} className="btn-outline justify-start !py-3">
            <Settings2 size={16} /> 签到时刻与调度
          </button>
        </div>
      </div>

      {/* 告警提醒明细（需重登账号，引导重新录入凭证） */}
      {reloginWarned > 0 && (
        <div className="mt-5 card p-5">
          <div className="flex items-center gap-2">
            <ShieldAlert size={16} className="text-amber-500" />
            <span className="text-sm font-medium">需要重新登录的账号</span>
          </div>
          <p className="mt-2 text-xs text-slate-400">
            以下账号凭据已永久失效（重新登录无法自动续期），请到账号管理页删除后重新录入。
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
