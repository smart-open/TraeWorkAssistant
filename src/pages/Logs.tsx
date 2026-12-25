import { useEffect, useState, useCallback, useRef } from 'react';
import { RefreshCw, Search, Trash2, Copy, ChevronLeft, ChevronRight, Eye, Eraser, Bug, FileText, X, List, ScrollText, FolderOpen } from 'lucide-react';
import PageHeader from '../components/PageHeader';
import { EmptyState, Modal } from '../components/ui';
import { useAppStore } from '../store';
import { api } from '../lib/tauri';
import { withMinDelay } from '../lib/delay';
import { copyText } from '../lib/clipboard';
import type { ApiLogEntry, ProxyLogEntry } from '../types';

const TYPES = [
  { v: 'all', label: '全部' },
  { v: 'proxy', label: '代理' },
  { v: 'checkin', label: '签到' },
  { v: 'switch', label: '切换' },
  { v: 'app', label: '应用' },
];

const typeColor: Record<string, string> = {
  proxy: 'text-sky-600 dark:text-sky-300',
  checkin: 'text-emerald-600 dark:text-emerald-300',
  switch: 'text-violet-600 dark:text-violet-300',
  app: 'text-amber-600 dark:text-amber-300',
  system: 'text-slate-500',
  error: 'text-rose-600 dark:text-rose-300',
};

// ======================== 运行日志 Tab ========================

function SystemLogsTab() {
  const logs = useAppStore((s) => s.logs);
  const proxyLog = useAppStore((s) => s.proxyLog);
  const refreshLogs = useAppStore((s) => s.refreshLogs);
  const refreshAccounts = useAppStore((s) => s.refreshAccounts);
  const toast = useAppStore((s) => s.pushToast);

  const [type, setType] = useState('all');
  const [kw, setKw] = useState('');
  const [date, setDate] = useState('');
  const [autoRefresh, setAutoRefresh] = useState(true);
  const [clearConfirm, setClearConfirm] = useState(false);
  const [clearing, setClearing] = useState(false);
  // 自动刷新轮询读取的关键字快照：输入经 onSearch/回车确认后才生效，避免每键重建 interval
  const kwRef = useRef('');

  useEffect(() => {
    void refreshLogs({ logType: type, date: date || undefined }, true);
  }, [type, date, refreshLogs]);

  useEffect(() => {
    if (!autoRefresh) return;
    const id = setInterval(() => {
      void refreshLogs({ logType: type, date: date || undefined, keyword: kwRef.current || undefined });
    }, 2000);
    return () => clearInterval(id);
  }, [autoRefresh, type, date, refreshLogs]);

  const onSearch = () => {
    kwRef.current = kw;
    void refreshLogs({ logType: type, date: date || undefined, keyword: kw || undefined }, true);
  };

  const copyProxyLog = async () => {
    if (proxyLog.length === 0) {
      toast('error', '暂无代理日志可复制');
      return;
    }
    if (await copyText(proxyLog.join('\n'))) {
      toast('success', '代理日志已复制');
    } else {
      toast('error', '复制失败');
    }
  };

  const copyLogs = async () => {
    if (logs.length === 0) {
      toast('error', '暂无日志可复制');
      return;
    }
    const text = logs.map((l) => `[${l.time}] [${l.log_type}] ${l.message}`).join('\n');
    if (await copyText(text)) {
      toast('success', '日志已复制');
    } else {
      toast('error', '复制失败');
    }
  };

  const clearProxyLog = () => {
    useAppStore.setState({ proxyLog: [] });
  };

  // T6：按类型清理日志文件（删除后写入方自动重建）
  const doClearLogs = async () => {
    setClearing(true);
    try {
      const removed = await api.misc.logsClear(type);
      toast('success', `日志已清理（删除 ${removed} 个文件）`);
      setClearConfirm(false);
      kwRef.current = kw;
      void refreshLogs({ logType: type, date: date || undefined, keyword: kw || undefined });
    } catch (e) {
      toast('error', `清理日志失败：${String(e)}`);
    } finally {
      setClearing(false);
    }
  };

  // 打开数据目录下的 logs 目录（issue #237：排障取证不必手找 data 文件夹）
  const openLogDir = async () => {
    try {
      await api.misc.openLogDir();
      toast('success', '已打开日志目录');
    } catch (e) {
      toast('error', `打开日志目录失败：${String(e)}`);
    }
  };

  return (
    <div className="grid min-h-0 flex-1 gap-3 grid-cols-[1fr_2fr]">
      {/* 实时代理输出 */}
      <div className="card flex min-h-0 flex-col p-3">
        <div className="mb-2 flex items-center justify-between">
          <h3 className="text-sm font-medium">实时代理输出</h3>
          <div className="flex items-center gap-2">
            <span className="text-xs text-slate-400">{proxyLog.length} 行</span>
            <button onClick={copyProxyLog} disabled={proxyLog.length === 0} className="btn-ghost !p-1" title="复制代理日志">
              <Copy size={13} />
            </button>
            <button onClick={clearProxyLog} disabled={proxyLog.length === 0} className="btn-ghost !p-1" title="清屏">
              <Eraser size={13} />
            </button>
          </div>
        </div>
        <pre className="flex-1 min-h-0 overflow-auto whitespace-pre-wrap break-all rounded-lg bg-slate-950 p-3 text-xs leading-5 text-emerald-200">
          {proxyLog.length === 0 ? '（暂无输出，启动代理后这里会滚动日志）' : proxyLog.join('\n')}
        </pre>
      </div>

      {/* 查询日志 */}
      <div className="card flex min-h-0 flex-col p-3">
        <div className="mb-2 flex items-center gap-2">
          <select value={type} onChange={(e) => setType(e.target.value)} className="input !py-1.5 !text-xs w-28">
            {TYPES.map((t) => (
              <option key={t.v} value={t.v}>{t.label}</option>
            ))}
          </select>
          <input type="date" value={date} onChange={(e) => setDate(e.target.value)} className="input !py-1.5 !text-xs w-36" />
          <input
            value={kw}
            onChange={(e) => setKw(e.target.value)}
            onKeyDown={(e) => e.key === 'Enter' && onSearch()}
            placeholder="搜索关键字…"
            className="input !py-1.5 !text-xs flex-1"
          />
          <button onClick={copyLogs} disabled={logs.length === 0} className="btn-ghost !p-1.5" title="复制日志">
            <Copy size={14} />
          </button>
          <button
            onClick={() => void openLogDir()}
            className="btn-ghost !p-1.5"
            title="打开日志目录（app.log 等文件所在）"
          >
            <FolderOpen size={14} />
          </button>
          <button
            onClick={() => setClearConfirm(true)}
            disabled={clearing}
            className="btn-ghost !p-1.5 text-rose-500 hover:text-rose-600"
            title="清理当前类型日志"
          >
            <Trash2 size={14} />
          </button>
        </div>
        <div className="flex-1 min-h-0 overflow-auto rounded-lg bg-slate-50 p-2 text-xs dark:bg-zinc-950">
          {logs.length === 0 ? (
            <EmptyState icon={<Trash2 size={28} />} title="暂无日志" hint="尝试调整类型与关键字后查询。" />
          ) : (
            logs.map((l, i) => (
              <div key={i} className="flex gap-2 border-b border-slate-200 py-1 dark:border-zinc-800">
                <span className="shrink-0 font-mono text-slate-400">{l.time}</span>
                <span className={`shrink-0 ${typeColor[l.log_type] ?? 'text-slate-500'}`}>[{l.log_type}]</span>
                <span className="break-all">{l.message}</span>
              </div>
            ))
          )}
        </div>
      </div>

      {autoRefresh && proxyLog.length > 0 && (
        <div className="text-xs text-slate-400">实时模式已开启：代理输出最新置顶显示。</div>
      )}

      {/* 清理日志确认弹窗（T6） */}
      <Modal
        open={clearConfirm}
        onClose={() => !clearing && setClearConfirm(false)}
        title="清理日志"
        footer={
          <>
            <button onClick={() => setClearConfirm(false)} disabled={clearing} className="btn-ghost">
              取消
            </button>
            <button onClick={() => void doClearLogs()} disabled={clearing} className="btn-primary">
              <Trash2 size={14} /> {clearing ? '清理中…' : '确认清理'}
            </button>
          </>
        }
      >
        <p className="text-sm">
          将删除类型为「{TYPES.find((t) => t.v === type)?.label ?? type}」的日志文件，删除后不可恢复。
        </p>
        <p className="mt-1 text-xs text-slate-400">日志文件会在后续写入时自动重建，不影响应用运行。</p>
      </Modal>
    </div>
  );
}

// ======================== 代理日志 Tab ========================

const PAGE_SIZE = 30;

function ProxyLogsTab() {
  const toast = useAppStore((s) => s.pushToast);
  const [entries, setEntries] = useState<ProxyLogEntry[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(0);
  const [kw, setKw] = useState('');
  const [startDate, setStartDate] = useState('');
  const [endDate, setEndDate] = useState('');
  const [loading, setLoading] = useState(false);
  const [detail, setDetail] = useState<string | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const detailReqId = useRef(0);
  // 代理日志列表请求序号（审查修复 P1-18：搜索翻页并发请求乱序覆盖）
  const listReqId = useRef(0);

  const fetchList = useCallback(async () => {
    // 审查修复（P1-18）：搜索时 setPage(0) 与旧 page 闭包会并发发出两个请求且无序号
    // 守卫，旧页响应后到会用旧数据覆盖新页——加请求序号（对齐同文件 detailReqId 模式）
    const reqId = ++listReqId.current;
    setLoading(true);
    try {
      const r = await api.misc.proxyLogsList({
        keyword: kw || undefined,
        startTime: startDate ? `${startDate} 00:00:00` : undefined,
        endTime: endDate ? `${endDate} 23:59:59` : undefined,
        offset: page * PAGE_SIZE,
        limit: PAGE_SIZE,
      });
      if (listReqId.current !== reqId) return; // 已被更新的请求取代
      setEntries(r.entries);
      setTotal(r.total);
    } catch (e) {
      if (listReqId.current !== reqId) return;
      toast('error', `查询代理日志失败：${String(e)}`);
    } finally {
      if (listReqId.current === reqId) setLoading(false);
    }
  }, [kw, startDate, endDate, page, toast]);

  useEffect(() => {
    void fetchList();
  }, [fetchList]);

  const onSearch = () => {
    // 审查复核（docker B23）：page ≠ 0 时仅 setPage(0)——fetchList 依赖 page，
    // 直接再调会与 effect 触发的新请求并发（reqId 守卫虽防乱序覆盖，仍多打
    // 一次后端日志解析）；page 已为 0 时 effect 不会触发，需手动取数
    if (page === 0) {
      void fetchList();
    } else {
      setPage(0);
    }
  };

  const showDetail = async (id: string) => {
    const reqId = ++detailReqId.current;
    setDetailLoading(true);
    setDetail('');
    try {
      const raw = await api.misc.proxyLogDetail(id);
      if (detailReqId.current !== reqId) return; // 已被取消
      setDetail(raw);
    } catch (e) {
      if (detailReqId.current !== reqId) return;
      toast('error', `获取详情失败：${String(e)}`);
    } finally {
      if (detailReqId.current === reqId) setDetailLoading(false);
    }
  };

  const closeDetail = () => {
    detailReqId.current++; // 使正在进行的请求失效
    setDetail(null);
    setDetailLoading(false);
  };

  const copyDetail = async () => {
    if (!detail) return;
    if (await copyText(detail)) {
      toast('success', '已复制到剪贴板');
    } else {
      toast('error', '复制失败');
    }
  };

  const totalPages = Math.ceil(total / PAGE_SIZE);

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-3">
      {/* 过滤栏 */}
      <div className="card flex flex-wrap items-center gap-2 p-3">
        <input
          type="date"
          value={startDate}
          onChange={(e) => setStartDate(e.target.value)}
          className="input !py-1.5 !text-xs w-36"
          title="开始日期"
        />
        <span className="text-xs text-slate-400">至</span>
        <input
          type="date"
          value={endDate}
          onChange={(e) => setEndDate(e.target.value)}
          className="input !py-1.5 !text-xs w-36"
          title="结束日期"
        />
        <input
          value={kw}
          onChange={(e) => setKw(e.target.value)}
          onKeyDown={(e) => e.key === 'Enter' && onSearch()}
          placeholder="搜索关键字（URL/Header/Body）…"
          className="input !py-1.5 !text-xs flex-1"
        />
        <button onClick={onSearch} disabled={loading} className="btn-outline !py-1.5">
          <Search size={14} /> 查询
        </button>
        <button onClick={() => { setKw(''); setStartDate(''); setEndDate(''); setPage(0); }} className="btn-ghost !py-1.5">
          <RefreshCw size={14} /> 重置
        </button>
      </div>

      {/* 列表 */}
      <div className="card flex min-h-0 flex-1 flex-col overflow-hidden">
        <div className="flex items-center justify-between border-b border-slate-100 px-3 py-2 dark:border-zinc-800">
          <span className="text-sm font-medium">
            代理请求日志 {loading ? '(加载中…)' : `(${total} 条)`}
          </span>
          {total > 0 && (
            <span className="text-xs text-slate-400">
              第 {page * PAGE_SIZE + 1}-{Math.min((page + 1) * PAGE_SIZE, total)} 条 / 共 {totalPages} 页
            </span>
          )}
        </div>
        <div className="flex-1 min-h-0 overflow-auto">
          {entries.length === 0 ? (
            <div className="p-6">
              <EmptyState icon={<Trash2 size={28} />} title="暂无代理日志" hint="启动代理后，拦截到的请求会记录在这里。" />
            </div>
          ) : (
            <table className="w-full text-sm">
              <thead className="sticky top-0 bg-slate-50 text-xs uppercase text-slate-500 dark:bg-zinc-900">
                <tr>
                  <th className="px-3 py-2 text-left">时间</th>
                  <th className="px-3 py-2 text-left">方法</th>
                  <th className="px-3 py-2 text-left">主机</th>
                  <th className="px-3 py-2 text-left">路径</th>
                  <th className="px-3 py-2 text-left">状态</th>
                  <th className="px-3 py-2 text-right">大小</th>
                  <th className="px-3 py-2 text-left">SSE摘要</th>
                  <th className="px-3 py-2 text-right">操作</th>
                </tr>
              </thead>
              <tbody>
                {entries.map((e) => (
                  <tr key={e.id} className="border-t border-slate-100 hover:bg-slate-50 dark:border-zinc-800 dark:hover:bg-zinc-800/50">
                    <td className="px-3 py-2 whitespace-nowrap font-mono text-xs text-slate-500">{e.timestamp}</td>
                    <td className="px-3 py-2">
                      <span className={`chip whitespace-nowrap ${
                        e.method === 'WebSocket' ? 'bg-violet-100 text-violet-700 dark:bg-violet-500/15 dark:text-violet-300' :
                        e.method === 'HTTP GET' ? 'bg-sky-100 text-sky-700 dark:bg-sky-500/15 dark:text-sky-300' :
                        e.method === 'HTTP POST' ? 'bg-emerald-100 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-300' :
                        e.method === 'HTTP PUT' || e.method === 'HTTP PATCH' ? 'bg-amber-100 text-amber-700 dark:bg-amber-500/15 dark:text-amber-300' :
                        e.method === 'HTTP DELETE' ? 'bg-rose-100 text-rose-700 dark:bg-rose-500/15 dark:text-rose-300' :
                        'bg-slate-100 text-slate-600 dark:bg-zinc-800 dark:text-zinc-300'
                      }`}>
                        {e.method}
                      </span>
                    </td>
                    <td className="px-3 py-2 text-xs font-mono text-slate-600 dark:text-zinc-400">{e.host}</td>
                    <td className="px-3 py-2 text-xs text-slate-500 max-w-xs truncate" title={e.path}>{e.path}</td>
                    <td className="px-3 py-2">
                      <span className={`text-xs font-mono ${
                        e.status.startsWith('2') ? 'text-emerald-500' :
                        e.status.startsWith('4') || e.status.startsWith('5') ? 'text-rose-500' :
                        'text-slate-500'
                      }`}>
                        {e.status}
                      </span>
                    </td>
                    <td className="px-3 py-2 text-right text-xs text-slate-400 tabular-nums">
                      {e.size > 1024 ? `${(e.size / 1024).toFixed(1)}KB` : `${e.size}B`}
                    </td>
                    <td className="px-3 py-2 text-xs">
                      {e.sse_model || e.sse_tokens ? (
                        <div className="flex flex-col gap-0.5">
                          {e.sse_model && (
                            <span className="text-sky-500 font-medium">{e.sse_model}</span>
                          )}
                          {e.sse_tokens && (
                            <span className="text-slate-400 font-mono">{e.sse_tokens}</span>
                          )}
                        </div>
                      ) : (
                        <span className="text-slate-300">-</span>
                      )}
                    </td>
                    <td className="px-3 py-2 text-right">
                      <button onClick={() => void showDetail(e.id)} className="btn-ghost !p-1.5" title="查看详情">
                        <Eye size={14} />
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>
        {/* 分页 */}
        {totalPages > 1 && (
          <div className="flex items-center justify-between border-t border-slate-100 px-3 py-2 dark:border-zinc-800">
            <button
              onClick={() => setPage((p) => Math.max(0, p - 1))}
              disabled={page === 0}
              className="btn-outline !py-1 disabled:opacity-40"
            >
              <ChevronLeft size={14} /> 上一页
            </button>
            <span className="text-xs text-slate-400">{page + 1} / {totalPages}</span>
            <button
              onClick={() => setPage((p) => Math.min(totalPages - 1, p + 1))}
              disabled={page >= totalPages - 1}
              className="btn-outline !py-1 disabled:opacity-40"
            >
              下一页 <ChevronRight size={14} />
            </button>
          </div>
        )}
      </div>

      {/* 详情弹窗 */}
      <Modal
        open={detail !== null || detailLoading}
        onClose={closeDetail}
        title="请求详情"
        footer={
          <>
            <button onClick={closeDetail} className="btn-ghost">关闭</button>
            <button onClick={copyDetail} disabled={!detail} className="btn-primary">
              <Copy size={14} /> 复制
            </button>
          </>
        }
      >
        {detailLoading ? (
          <div className="py-8 text-center text-sm text-slate-400">加载中…</div>
        ) : (
          <>
            {/* L-7：超长详情仅渲染截断文本防卡死；复制按钮仍取全量 */}
            {detail !== null && detail.length > PROXY_DETAIL_MAX_CHARS && (
              <p className="mb-2 rounded-lg border border-amber-200 bg-amber-50 px-2 py-1 text-xs text-amber-700 dark:border-amber-700 dark:bg-amber-900/20 dark:text-amber-300">
                日志过长（共 {detail.length.toLocaleString()} 字符），仅显示前 {PROXY_DETAIL_MAX_CHARS.toLocaleString()} 字符，复制仍取全量。
              </p>
            )}
            <pre className="max-h-[60vh] overflow-auto whitespace-pre-wrap break-all rounded-lg bg-slate-50 p-3 text-xs dark:bg-zinc-950">
              {detail !== null && detail.length > PROXY_DETAIL_MAX_CHARS ? detail.slice(0, PROXY_DETAIL_MAX_CHARS) : detail}
            </pre>
          </>
        )}
      </Modal>
    </div>
  );
}

// ======================== API 请求日志 Tab ========================

// ======================== F-84 结构化「最近请求」视图 ========================

const RECENT_PAGE_SIZE = 50;
const RECENT_POOLS = [
  { v: 'all', label: '全部' },
  { v: 'trae', label: 'Trae' },
  { v: 'buddy', label: 'Buddy' },
  { v: 'buddy-ai', label: 'Buddy AI' },
  { v: 'qoder', label: 'Qoder' },
  { v: 'codearts', label: 'CodeArts' },
  { v: 'custom', label: '自定义' },
];
const RECENT_RESULTS = [
  { v: 'all', label: '全部' },
  { v: 'ok', label: '成功' },
  { v: 'fail', label: '失败' },
];

/** 状态着色：2xx 成功 / 429 与 4xx 降级琥珀 / 5xx 失败红 */
function statusChipCls(status: number): string {
  if (status >= 200 && status < 300) {
    return 'bg-emerald-100 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-300';
  }
  if (status >= 400 && status < 500) {
    return 'bg-amber-100 text-amber-700 dark:bg-amber-500/15 dark:text-amber-300';
  }
  return 'bg-rose-100 text-rose-700 dark:bg-rose-500/15 dark:text-rose-300';
}

function ApiRecentRequests({ reloadTick }: { reloadTick: number }) {
  // D-14：可选时间窗口（后端 api_logs_recent 默认 3 天），供「天数」按钮组切换
  const RECENT_DAYS = [1, 3, 7, 14, 30] as const;
  const [rows, setRows] = useState<ApiLogEntry[]>([]);
  const [total, setTotal] = useState(0);
  const [truncated, setTruncated] = useState(false);
  const [page, setPage] = useState(1);
  const [pool, setPool] = useState('all');
  const [result, setResult] = useState('all');
  const [loading, setLoading] = useState(false);
  // D-14：当前窗口天数；daysRef 双轨记录，防 load 闭包拿到旧值
  const [days, setDays] = useState(3);
  const daysRef = useRef(3);
  const reqIdRef = useRef(0);
  // issue #300：latestRef 双轨记录当前查询参数，避免 effect 闭包拿到旧值；
  // 初始值 = 初始状态，在 load 入口同步写入（审查修复：不再渲染期赋值，
  // 防翻页在途时顶部刷新经渲染读到旧页参数重查旧页）
  const latestRef = useRef({ page: 1, pool: 'all', result: 'all' });

  const load = useCallback(async (p: number, pf: string, rf: string, d?: number) => {
    // latestRef 在入口同步写入（与 daysRef 双轨模式一致），保证翻页在途时
    // 顶部「刷新」重查的也是最新请求参数；请求失败且本请求仍为最新时回滚，
    // 防刷新按 UI 未提交的页码重查（审查修复）
    const prevLatest = latestRef.current;
    latestRef.current = { page: p, pool: pf, result: rf };
    const reqId = ++reqIdRef.current;
    setLoading(true);
    try {
      const r = await api.apiServer.logsRecent({
        // D-14：显式天数优先，未传时回落 daysRef（避免回调闭包旧值）
        days: d ?? daysRef.current,
        page: p,
        pageSize: RECENT_PAGE_SIZE,
        pool: pf === 'all' ? undefined : pf,
        result: rf === 'all' ? undefined : (rf as 'ok' | 'fail'),
      });
      if (reqIdRef.current !== reqId) return;
      setRows(r.rows);
      setTotal(r.total);
      setTruncated(r.truncated);
      setPage(p);
    } catch {
      // 静默：查询失败保留上一页数据（日志面板非关键路径）；latestRef 回滚
      // 到请求前值（被更新的请求接管时其入口写入应保留，故带 reqId 守卫）
      if (reqIdRef.current === reqId) latestRef.current = prevLatest;
    } finally {
      if (reqIdRef.current === reqId) setLoading(false);
    }
  }, []);

  // issue #300：首挂载加载 + 顶部「刷新」递增 reloadTick 重查共用同一 effect，
  // 按当前筛选/页码重新查询（latestRef 提供最新参数，无闭包旧值问题）
  useEffect(() => {
    const { page: p, pool: pf, result: rf } = latestRef.current;
    void load(p, pf, rf);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [reloadTick]);

  const totalPages = Math.max(1, Math.ceil(total / RECENT_PAGE_SIZE));

  return (
    <div className="p-4">
      {/* 筛选条 */}
      <div className="mb-3 flex flex-wrap items-center gap-2 rounded-lg border border-slate-200/70 bg-slate-50/60 p-2.5 dark:border-zinc-700/50 dark:bg-zinc-800/30">
        <span className="text-xs text-slate-400">池</span>
        <div className="flex flex-wrap gap-1">
          {RECENT_POOLS.map((p) => (
            <button
              key={p.v}
              className={`rounded-md px-2 py-0.5 text-xs font-medium transition ${
                pool === p.v
                  ? 'bg-zinc-800 text-white dark:bg-zinc-200 dark:text-zinc-900'
                  : 'bg-white text-slate-500 hover:bg-slate-100 dark:bg-zinc-800 dark:text-zinc-400 dark:hover:bg-zinc-700'
              }`}
              disabled={loading}
              onClick={() => { setPool(p.v); void load(1, p.v, result); }}
            >
              {p.label}
            </button>
          ))}
        </div>
        <span className="ml-2 text-xs text-slate-400">结果</span>
        <div className="flex gap-1">
          {RECENT_RESULTS.map((r) => (
            <button
              key={r.v}
              className={`rounded-md px-2 py-0.5 text-xs font-medium transition ${
                result === r.v
                  ? 'bg-zinc-800 text-white dark:bg-zinc-200 dark:text-zinc-900'
                  : 'bg-white text-slate-500 hover:bg-slate-100 dark:bg-zinc-800 dark:text-zinc-400 dark:hover:bg-zinc-700'
              }`}
              disabled={loading}
              onClick={() => { setResult(r.v); void load(1, pool, r.v); }}
            >
              {r.label}
            </button>
          ))}
        </div>
        <span className="ml-2 text-xs text-slate-400">天数</span>
        <div className="flex gap-1">
          {RECENT_DAYS.map((d) => (
            <button
              key={d}
              className={`rounded-md px-2 py-0.5 text-xs font-medium transition ${
                days === d
                  ? 'bg-zinc-800 text-white dark:bg-zinc-200 dark:text-zinc-900'
                  : 'bg-white text-slate-500 hover:bg-slate-100 dark:bg-zinc-800 dark:text-zinc-400 dark:hover:bg-zinc-700'
              }`}
              disabled={loading}
              onClick={() => { setDays(d); daysRef.current = d; void load(1, pool, result, d); }}
            >
              {d}
            </button>
          ))}
        </div>
        <span className="ml-auto flex items-center gap-2 text-xs text-slate-400">
          {truncated && (
            <span className="rounded-md bg-amber-100 px-2 py-0.5 font-medium text-amber-700 dark:bg-amber-500/15 dark:text-amber-300">
              已达解析上限
            </span>
          )}
          共 {total.toLocaleString()} 条
          <button
            className="btn-ghost flex items-center gap-1 !p-1 text-xs"
            onClick={() => void load(page, pool, result)}
            disabled={loading}
            title="刷新"
          >
            <RefreshCw size={12} className={loading ? 'animate-spin' : ''} />
          </button>
        </span>
      </div>

      {/* 请求表 */}
      <div className="max-h-[480px] overflow-auto rounded-lg border border-slate-200/70 dark:border-zinc-700/50">
        <table className="w-full table-fixed text-left text-xs">
          <thead className="sticky top-0 bg-slate-50 text-[11px] text-slate-400 dark:bg-zinc-800/80 dark:text-zinc-500">
            <tr className="border-b border-slate-200 dark:border-zinc-700">
              <th className="w-[13%] px-2 py-2 font-medium">时间</th>
              <th className="w-[19%] px-2 py-2 font-medium">端点</th>
              <th className="w-[14%] px-2 py-2 font-medium">模型</th>
              <th className="w-[9%] px-2 py-2 font-medium">池</th>
              <th className="w-[12%] px-2 py-2 font-medium">账号</th>
              <th className="w-[7%] px-2 py-2 text-center font-medium">状态</th>
              <th className="w-[8%] px-2 py-2 text-right font-medium">耗时</th>
              <th className="w-[8%] px-2 py-2 text-right font-medium">TTFT</th>
              <th className="w-[10%] px-2 py-2 font-medium">失败原因</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r, i) => (
              <tr
                key={`${r.date}-${r.time}-${i}`}
                className="border-b border-slate-100 hover:bg-slate-50/70 dark:border-zinc-800 dark:hover:bg-zinc-800/40"
              >
                <td className="truncate px-2 py-1.5 font-mono text-slate-500 dark:text-zinc-400" title={`${r.date} ${r.time}`}>
                  {r.date.slice(5)} {r.time}
                </td>
                <td className="truncate px-2 py-1.5 font-mono text-slate-600 dark:text-zinc-300" title={`${r.method} ${r.path}${r.stream ? '（流式）' : ''}`}>
                  {r.path}
                  {r.stream && <span className="ml-1 text-[10px] text-sky-500">SSE</span>}
                </td>
                <td className="truncate px-2 py-1.5 text-slate-600 dark:text-zinc-300" title={r.model}>{r.model}</td>
                <td className="truncate px-2 py-1.5 text-slate-500 dark:text-zinc-400">{r.pool}</td>
                <td className="truncate px-2 py-1.5 text-slate-600 dark:text-zinc-300" title={`${r.acct}（${r.keyName}）`}>{r.acct}</td>
                <td className="px-2 py-1.5 text-center">
                  <span className={`inline-block rounded px-1.5 py-0.5 text-[10px] font-semibold ${statusChipCls(r.status)}`}>
                    {r.status}
                  </span>
                </td>
                <td className="px-2 py-1.5 text-right font-mono text-slate-500 dark:text-zinc-400">
                  {r.durationMs >= 1000 ? `${(r.durationMs / 1000).toFixed(1)}s` : `${r.durationMs}ms`}
                </td>
                <td className="px-2 py-1.5 text-right font-mono text-slate-400 dark:text-zinc-500">
                  {r.ttfbMs != null ? `${r.ttfbMs}ms` : '-'}
                </td>
                <td className="truncate px-2 py-1.5 text-rose-600 dark:text-rose-300" title={r.error ?? undefined}>
                  {r.error ?? ''}
                </td>
              </tr>
            ))}
            {loading && (
              <tr>
                <td colSpan={9} className="px-2 py-6 text-center text-slate-400">
                  加载中…
                </td>
              </tr>
            )}
            {rows.length === 0 && !loading && (
              <tr>
                <td colSpan={9} className="px-2 py-6 text-center text-slate-400">
                  {/* M-7：total 为筛选后计数，文案分场景——有筛选用筛选文案，无筛选才提天数 */}
                  {(pool !== 'all' || result !== 'all') ? '当前筛选无匹配请求' : `最近 ${days} 天无请求`}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>

      {/* 分页条 */}
      {totalPages > 1 && (
        <div className="mt-2 flex items-center justify-end gap-2 text-xs text-slate-500 dark:text-zinc-400">
          <span>第 {page} / {totalPages} 页</span>
          <button
            className="btn-outline flex items-center gap-1 px-2 py-1 text-xs"
            disabled={page <= 1 || loading}
            onClick={() => void load(page - 1, pool, result)}
          >
            <ChevronLeft size={12} />
            上一页
          </button>
          <button
            className="btn-outline flex items-center gap-1 px-2 py-1 text-xs"
            disabled={page >= totalPages || loading}
            onClick={() => void load(page + 1, pool, result)}
          >
            下一页
            <ChevronRight size={12} />
          </button>
        </div>
      )}
    </div>
  );
}

/** 整日日志内容渲染软上限：超过时截断展示，避免超大 <pre> 卡死主线程 */
const MAX_API_LOG_CHARS = 200_000;
/** 代理详情弹窗渲染软上限（同上）：超长仅展示截断文本，复制仍取全量 */
const PROXY_DETAIL_MAX_CHARS = 200_000;

function ApiLogsTab() {
  const toast = useAppStore((s) => s.pushToast);

  const [dates, setDates] = useState<string[]>([]);
  const [selected, setSelected] = useState('');
  const [content, setContent] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [debugEnabled, setDebugEnabled] = useState(false);
  const [togglingDebug, setTogglingDebug] = useState(false);
  const [running, setRunning] = useState(false);
  const [kw, setKw] = useState('');
  const [startTime, setStartTime] = useState('');
  const [endTime, setEndTime] = useState('');
  const [searching, setSearching] = useState(false);
  const [filtered, setFiltered] = useState(false);
  // F-84：视图切换（结构化最近请求 / 原始整日文本）
  const [view, setView] = useState<'recent' | 'raw'>('recent');
  // issue #300：顶部「刷新」递增 tick，触发「最近请求」子组件按当前筛选重查
  const [reloadTick, setReloadTick] = useState(0);

  // 当前选中日期的 ref：loadDates 不再依赖 selected 状态，避免 selected 变化导致 effect 二次拉取
  const selectedRef = useRef('');

  const loadDates = useCallback(async () => {
    setRefreshing(true);
    try {
      const d = await withMinDelay(api.apiServer.logsList());
      setDates(d);
      if (d.length > 0 && !selectedRef.current) {
        selectedRef.current = d[0];
        setSelected(d[0]);
        void loadDetail(d[0]);
      }
    } catch (e) {
      // F13：失败补 toast，与「确无日志」区分
      toast('error', `读取日志日期列表失败：${String(e)}`);
    } finally {
      setRefreshing(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // issue #300：顶部「刷新」= 刷新日期列表 + 按当前视图重载内容
  const refreshAll = async () => {
    setRefreshing(true);
    try {
      const d = await withMinDelay(api.apiServer.logsList());
      setDates(d);
      // 审查修复：前两个分支去掉 view 守卫直接 loadDetail——recent 视图下选中
      // 日期被改写但 content 仍是旧日期，切到「原始日志」视图时内容与选中错位
      //（recent 视图多一次请求可接受；loadDetail 内部仅重置原始日志视图的
      // 搜索状态与 content，对 recent 子组件自身状态无副作用）
      if (d.length > 0 && !selectedRef.current) {
        selectedRef.current = d[0];
        setSelected(d[0]);
        void loadDetail(d[0]);
      } else if (d.length > 0 && selectedRef.current && !d.includes(selectedRef.current)) {
        // 当前选中日期已被清理/不存在 → 回退到最新一天
        selectedRef.current = d[0];
        setSelected(d[0]);
        void loadDetail(d[0]);
      } else if (d.length === 0 && selectedRef.current) {
        // 日志全部清理 → 清空选中态与内容，避免残留旧数据；
        // 审查修复（L2）：同步重置原始日志搜索态，防清空后切原始视图残留旧关键词
        selectedRef.current = '';
        setSelected('');
        setContent(null);
        setFiltered(false);
        setKw('');
        setStartTime('');
        setEndTime('');
      } else if (view === 'raw' && selectedRef.current) {
        // 原始日志视图：重拉当前选中日期内容（含已过滤态则回到原始整日内容）
        void loadDetail(selectedRef.current);
      }
    } catch (e) {
      // F13：失败补 toast，与「确无日志」区分
      toast('error', `读取日志日期列表失败：${String(e)}`);
    } finally {
      setRefreshing(false);
    }
    // 「最近请求」视图：递增 tick 让子组件按当前筛选/页码重查
    if (view === 'recent') {
      setReloadTick((t) => t + 1);
    }
  };

  const loadDetail = useCallback(async (date: string) => {
    setLoading(true);
    selectedRef.current = date;
    setSelected(date);
    setFiltered(false);
    setKw('');
    setStartTime('');
    setEndTime('');
    try {
      const c = await withMinDelay(api.apiServer.logsDetail(date));
      setContent(c);
    } catch (e) {
      // F13：失败补 toast，与「确无日志」区分
      setContent(null);
      toast('error', `读取 ${date} 日志内容失败：${String(e)}`);
    } finally {
      setLoading(false);
    }
  }, []);

  const search = async () => {
    if (!selected) return;
    setSearching(true);
    setFiltered(true);
    try {
      const c = await withMinDelay(api.apiServer.logsSearch({
        date: selected,
        startTime: startTime.trim() || undefined,
        endTime: endTime.trim() || undefined,
        keyword: kw.trim() || undefined,
      }));
      setContent(c);
    } catch (e) {
      // F13：失败补 toast，与「搜索无结果」区分
      setContent(null);
      toast('error', `日志搜索失败：${String(e)}`);
    } finally {
      setSearching(false);
    }
  };

  const resetSearch = async () => {
    setKw('');
    setStartTime('');
    setEndTime('');
    setFiltered(false);
    await loadDetail(selected);
  };

  const toggleDebug = async () => {
    setTogglingDebug(true);
    try {
      const newVal = await withMinDelay(api.apiServer.debugToggle());
      setDebugEnabled(newVal);
      toast(newVal ? 'success' : 'info', `Debug 模式已${newVal ? '开启' : '关闭'}`);
    } catch (err) {
      toast('error', `切换 Debug 失败：${String(err)}`);
    } finally {
      setTogglingDebug(false);
    }
  };

  const checkStatus = useCallback(async () => {
    try {
      const s = await api.apiServer.status();
      setRunning(s.running);
      if (s.running) {
        try {
          setDebugEnabled(await api.apiServer.debugStatus());
        } catch { /* ignore */ }
      } else {
        setDebugEnabled(false);
      }
    } catch { /* ignore */ }
  }, []);

  useEffect(() => {
    void loadDates();
    void checkStatus();
    const id = setInterval(() => void checkStatus(), 5000);
    return () => clearInterval(id);
  }, [loadDates, checkStatus]);

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-3">
      {/* 工具栏 */}
      <div className="card overflow-hidden">
        <div className="flex items-center justify-between border-b border-slate-100 px-4 py-3 dark:border-zinc-800">
          <div className="flex items-center gap-2">
            <FileText size={16} className="text-slate-400 dark:text-zinc-500" />
            <h2 className="text-sm font-semibold text-slate-700 dark:text-zinc-200">API 请求日志</h2>
            {selected && (
              <span className="rounded-md bg-slate-100 px-2 py-0.5 text-xs font-medium text-slate-500 dark:bg-zinc-800 dark:text-zinc-400">
                {selected}
              </span>
            )}
            <span className={`rounded-md px-2 py-0.5 text-xs font-medium ${
              running
                ? 'bg-emerald-100 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-300'
                : 'bg-slate-100 text-slate-500 dark:bg-zinc-800 dark:text-zinc-400'
            }`}>
              {running ? '服务运行中' : '服务未启动'}
            </span>
          </div>
          <div className="flex items-center gap-2">
            {/* F-84：视图切换（结构化 / 原始文本） */}
            <div className="flex overflow-hidden rounded-lg border border-slate-200 dark:border-zinc-700">
              <button
                className={`flex items-center gap-1 px-2 py-1 text-xs font-medium transition ${
                  view === 'recent'
                    ? 'bg-zinc-800 text-white dark:bg-zinc-200 dark:text-zinc-900'
                    : 'text-slate-500 hover:bg-slate-100 dark:text-zinc-400 dark:hover:bg-zinc-800'
                }`}
                onClick={() => setView('recent')}
                title="结构化最近请求（池/账号/结果/耗时/TTFT）"
              >
                <List size={12} />
                最近请求
              </button>
              <button
                className={`flex items-center gap-1 px-2 py-1 text-xs font-medium transition ${
                  view === 'raw'
                    ? 'bg-zinc-800 text-white dark:bg-zinc-200 dark:text-zinc-900'
                    : 'text-slate-500 hover:bg-slate-100 dark:text-zinc-400 dark:hover:bg-zinc-800'
                }`}
                onClick={() => setView('raw')}
                title="原始整日文本日志"
              >
                <ScrollText size={12} />
                原始日志
              </button>
            </div>
            <button
              className={`flex items-center gap-1 rounded-lg px-2.5 py-1 text-xs font-medium transition ${
                debugEnabled
                  ? 'bg-amber-100 text-amber-700 dark:bg-amber-500/15 dark:text-amber-300'
                  : 'text-slate-400 hover:bg-slate-100 hover:text-slate-600 dark:text-zinc-500 dark:hover:bg-zinc-800 dark:hover:text-zinc-300'
              } ${!running || togglingDebug ? 'cursor-not-allowed opacity-50' : ''}`}
              onClick={() => void toggleDebug()}
              disabled={!running || togglingDebug}
              title={running ? '开启后记录完整请求/响应信息' : '需先启动API网关'}
            >
              <Bug size={13} className={togglingDebug ? 'animate-pulse' : ''} />
              {togglingDebug ? '切换中…' : `Debug ${debugEnabled ? 'ON' : 'OFF'}`}
            </button>
            <button
              className="btn-ghost flex items-center gap-1 text-xs"
              onClick={() => void refreshAll()}
              disabled={refreshing}
            >
              <RefreshCw size={13} className={refreshing ? 'animate-spin' : ''} />
              {refreshing ? '刷新中…' : '刷新'}
            </button>
          </div>
        </div>

        {view === 'recent' ? (
          <ApiRecentRequests reloadTick={reloadTick} />
        ) : dates.length === 0 ? (
          <p className="py-12 text-center text-sm text-slate-400">暂无日志</p>
        ) : (
          <div className="p-4">
            {/* 日期选择 */}
            <div className="mb-3 flex flex-wrap gap-1.5">
              {dates.map((d) => (
                <button
                  key={d}
                  className={`rounded-lg px-2.5 py-1 text-xs font-medium transition-all ${
                    selected === d
                      ? 'bg-zinc-800 text-white shadow-soft dark:bg-zinc-200 dark:text-zinc-900'
                      : 'bg-slate-100 text-slate-500 hover:bg-slate-200 dark:bg-zinc-800 dark:text-zinc-400 dark:hover:bg-zinc-700'
                  }`}
                  onClick={() => void loadDetail(d)}
                >
                  {d}
                </button>
              ))}
            </div>

            {/* 搜索栏 */}
            <div className="mb-3 flex flex-wrap items-center gap-2 rounded-lg border border-slate-200/70 bg-slate-50/60 p-2.5 dark:border-zinc-700/50 dark:bg-zinc-800/30">
              <div className="flex items-center gap-1">
                <input
                  type="time"
                  value={startTime}
                  onChange={(e) => setStartTime(e.target.value)}
                  className="input h-8 w-28 py-0 text-xs"
                  placeholder="开始"
                />
                <span className="text-xs text-slate-400">→</span>
                <input
                  type="time"
                  value={endTime}
                  onChange={(e) => setEndTime(e.target.value)}
                  className="input h-8 w-28 py-0 text-xs"
                  placeholder="结束"
                />
              </div>
              <div className="relative flex-1 min-w-[140px]">
                <Search size={13} className="absolute left-2 top-1/2 -translate-y-1/2 text-slate-400" />
                <input
                  type="text"
                  value={kw}
                  onChange={(e) => setKw(e.target.value)}
                  onKeyDown={(e) => { if (e.key === 'Enter') void search(); }}
                  className="input h-8 w-full py-0 pl-7 pr-3 text-xs"
                  placeholder="关键字搜索（不区分大小写）"
                />
              </div>
              <button
                className="btn-primary h-8 px-3 py-0 text-xs"
                onClick={() => void search()}
                disabled={searching || !selected}
              >
                <Search size={12} />
                {searching ? '搜索中…' : '搜索'}
              </button>
              {filtered && (
                <button
                  className="btn-outline h-8 px-3 py-0 text-xs"
                  onClick={() => void resetSearch()}
                  disabled={searching}
                >
                  <X size={12} />
                  清除
                </button>
              )}
              {filtered && (
                <span className="rounded-md bg-amber-100 px-2 py-0.5 text-xs font-medium text-amber-700 dark:bg-amber-500/15 dark:text-amber-300">
                  已过滤
                </span>
              )}
            </div>

            {/* 日志内容 */}
            <div className="max-h-[480px] overflow-auto rounded-lg bg-slate-50 p-3 dark:bg-zinc-900/50">
              {loading || searching ? (
                <p className="py-4 text-center text-sm text-slate-400">{searching ? '搜索中…' : '加载中…'}</p>
              ) : content ? (
                <>
                  {content.length > MAX_API_LOG_CHARS && (
                    <p className="mb-2 rounded-lg border border-amber-200 bg-amber-50 px-2 py-1 text-xs text-amber-700 dark:border-amber-700 dark:bg-amber-900/20 dark:text-amber-300">
                      日志过长（共 {content.length.toLocaleString()} 字符），仅显示前 200,000 字符。请用关键字 / 时间段过滤缩小范围。
                    </p>
                  )}
                  <pre className="whitespace-pre-wrap break-all font-mono text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
                    {content.length > MAX_API_LOG_CHARS ? content.slice(0, MAX_API_LOG_CHARS) : content}
                  </pre>
                </>
              ) : (
                <p className="py-4 text-center text-sm text-slate-400">无内容</p>
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

// ======================== 主页面 ========================

export default function Logs({ embedded = false }: { embedded?: boolean }) {
  const [tab, setTab] = useState<'system' | 'proxy' | 'api'>('system');

  return (
    <div className="flex h-full animate-fade-in flex-col">
      {!embedded && (
        <PageHeader
          title="系统日志"
          desc="查看全部应用的运行日志、代理请求日志与 API 请求日志"
        />
      )}

      {/* Tab 切换 — 分段控件风格 */}
      <div className="mb-3 inline-flex items-center gap-1 rounded-xl border border-slate-200/80 bg-slate-50/80 p-1 dark:border-zinc-700/60 dark:bg-zinc-800/40">
        <button
          onClick={() => setTab('system')}
          className={`flex items-center gap-1.5 rounded-lg px-3.5 py-1.5 text-sm font-medium transition-all duration-200 ${
            tab === 'system'
              ? 'bg-white text-zinc-800 shadow-soft dark:bg-zinc-700 dark:text-zinc-50'
              : 'text-slate-500 hover:text-slate-700 dark:text-zinc-400 dark:hover:text-zinc-200'
          }`}
        >
          运行日志
        </button>
        <button
          onClick={() => setTab('proxy')}
          className={`flex items-center gap-1.5 rounded-lg px-3.5 py-1.5 text-sm font-medium transition-all duration-200 ${
            tab === 'proxy'
              ? 'bg-white text-zinc-800 shadow-soft dark:bg-zinc-700 dark:text-zinc-50'
              : 'text-slate-500 hover:text-slate-700 dark:text-zinc-400 dark:hover:text-zinc-200'
          }`}
        >
          代理日志
        </button>
        <button
          onClick={() => setTab('api')}
          className={`flex items-center gap-1.5 rounded-lg px-3.5 py-1.5 text-sm font-medium transition-all duration-200 ${
            tab === 'api'
              ? 'bg-white text-zinc-800 shadow-soft dark:bg-zinc-700 dark:text-zinc-50'
              : 'text-slate-500 hover:text-slate-700 dark:text-zinc-400 dark:hover:text-zinc-200'
          }`}
        >
          <FileText size={15} />
          API 请求日志
        </button>
      </div>

      {tab === 'system' && <SystemLogsTab />}
      {tab === 'proxy' && <ProxyLogsTab />}
      {tab === 'api' && <ApiLogsTab />}
    </div>
  );
}
