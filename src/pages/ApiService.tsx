import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, Activity, Eraser, Save, Layers, Pencil, Download, ToggleLeft, Gauge, Copy } from 'lucide-react';
import {
  BarChart,
  Bar,
  XAxis,
  YAxis,
  ResponsiveContainer,
  Tooltip,
  CartesianGrid,
} from 'recharts';
import PageHeader from '../components/PageHeader';
import { Badge, Modal, Spinner, StatCard } from '../components/ui';
import { useAppStore } from '../store';
import { useIsDark } from '../lib/useIsDark';
import { api } from '../lib/tauri';
import { withMinDelay } from '../lib/delay';
import { gatewayBaseUrl } from '../lib/gateway';
import { copyText } from '../lib/clipboard';
import { buildModelCopySnippet } from '../components/api/clientExamples';
import { RefreshTokenBadge } from './accounts/RefreshTokenBadge';
import { PoolHealthBadges } from '../components/api/PoolHealthBadges';
import type {
  PoolStatus,
  TraeModelMeta,
  UnifiedModel,
  UsageDayView,
  GroupView,
  ApiPoolFile,
  TagView,
} from '../types';

/**
 * Trae · 资源调度（unified-api-gateway-design §6.1，Phase 3）
 * 页内仅保留本应用资源级内容（自上而下）：积分体系说明 / 池指标行 / 账号池选择 / 模型目录（Trae）。
 * 模型目录数据源为统一目录聚合（api.apiServer.unifiedModels 过滤 Trae 源，§3.2 四层兜底），
 * 行内「编辑」弹框维护 L1 人工覆盖层（trae_model_meta_set/clear），保存后聚合视图即时生效。
 * 网关级功能（启停 / 接口配置 / API Keys / 生态接入 / 用量统计）已全部迁至
 * 全局 API 管理弹窗（左侧栏 KeyRound 图标），页内不再出现网关级内容。
 */

/** 思考档位选项（Trae 池编辑弹框多选，对应 wire light / high / extra_high，顺序固定） */
const EFFORT_OPTIONS = ['low', 'high', 'xhigh'] as const;

/** 表单数值解析：空串 → null（未设置）；非法数字或负数返回 NaN 由调用方拦截 */
const numOrNull = (s: string) => {
  const t = s.trim();
  if (t === '') return null;
  const n = Number(t);
  // 倍率/上下文/max_tokens 均无负值语义；min="0" 只约束 spinner，需在保存侧拦截
  return Number.isFinite(n) && n >= 0 ? n : NaN;
};

export default function ApiService() {
  const accounts = useAppStore((s) => s.accounts);
  const refreshAccounts = useAppStore((s) => s.refreshAccounts);
  const toast = useAppStore((s) => s.pushToast);
  const isDark = useIsDark();

  // ---- 池指标 / 账号池 ----
  const [poolStatus, setPoolStatus] = useState<PoolStatus[]>([]);
  const [enabledUids, setEnabledUids] = useState<Set<string>>(new Set());
  const [poolGroups, setPoolGroups] = useState<Set<string>>(new Set());
  // 共享标签筛选（P2 需求④）：与分组筛选取交集（D5），空 = 不限标签
  const [poolTags, setPoolTags] = useState<Set<string>>(new Set());
  const [tagDefs, setTagDefs] = useState<TagView[]>([]);
  // 池配置快照（保存防护：未加载成功时禁止保存，避免把成员/分组/标签清空）
  const [poolFile, setPoolFile] = useState<ApiPoolFile | null>(null);
  // Trae 池参与调度开关（每池自管开关；默认开 = 历史恒可用行为）
  const [traeEnabled, setTraeEnabled] = useState(true);
  // per-pool 调度参数（Trae 池专属，与 Buddy/Qoder 互不共享）：并发 0 = 不限、池粘性 0 = 关
  const [traeAccountConcurrencyLimit, setTraeAccountConcurrencyLimit] = useState(1);
  const [traePoolStickyTtlSecs, setTraePoolStickyTtlSecs] = useState(300);
  const [traeStickyTtlSecs, setTraeStickyTtlSecs] = useState(1800);
  // Trae 池竞速对冲阈值毫秒（0 = 关闭；缺省对齐后端 serde default 8s）
  const [traeHedgeThresholdMs, setTraeHedgeThresholdMs] = useState(8_000);
  // Trae 池伪流式开关（issue #241）：持久化保存（api_pool），重启保留；
  // null = 读取失败（开关置灰按默认关展示），点「刷新」可恢复
  const [traePseudoEnabled, setTraePseudoEnabled] = useState<boolean | null>(null);
  const [groups, setGroups] = useState<GroupView[]>([]);
  const [savingPool, setSavingPool] = useState(false);
  // 池保留积分 reset 按钮 in-flight（docker 批审查修复）：并发禁用防与保存链交错
  const [reserveResetSaving, setReserveResetSaving] = useState(false);
  const [clearingCooldowns, setClearingCooldowns] = useState(false);
  // 清除冷却二次确认（重置类操作需确认弹框，禁 window.confirm）
  const [cooldownConfirm, setCooldownConfirm] = useState(false);
  // 清除模型人工元数据二次确认（删除 L1 覆盖不可撤销）
  const [metaClearConfirm, setMetaClearConfirm] = useState(false);
  const [refreshingPool, setRefreshingPool] = useState(false);
  // 当日活跃账号数据源（今日用量桶的账号维度计数）
  const [usage, setUsage] = useState<UsageDayView[]>([]);
  // 近 30 天四池用量（T12d 堆叠柱状图；null = 加载失败不展示）
  const [usage30, setUsage30] = useState<{
    trae: UsageDayView[];
    wb: UsageDayView[];
    custom: UsageDayView[];
    qoder: UsageDayView[];
  } | null>(null);

  // ---- 模型目录（Trae 源） ----
  const [models, setModels] = useState<UnifiedModel[]>([]);
  const [loadingModels, setLoadingModels] = useState(false);
  const [syncingModels, setSyncingModels] = useState(false);
  // 编辑弹框（null = 关闭；表单留空 = 未设置，交由下层自动来源兜底）
  const [editing, setEditing] = useState<UnifiedModel | null>(null);
  const [fLabel, setFLabel] = useState('');
  const [fRate, setFRate] = useState('');
  const [fEfforts, setFEfforts] = useState<Set<string>>(new Set());
  const [fContext, setFContext] = useState('');
  const [fMaxTokens, setFMaxTokens] = useState('');
  const [fImage, setFImage] = useState<'' | 'true' | 'false'>('');
  // 渠道内单模型开关（issue #145）：'' = 默认启用（未设置），'false' = 禁用该模型
  const [fEnabled, setFEnabled] = useState<'' | 'true' | 'false'>('');
  const [savingMeta, setSavingMeta] = useState(false);
  // metaGet 回填中（issue #146）：回填完成前禁用表单与保存/清除按钮，
  // 防止用户基于残留/空表单提前保存、或输入被异步回填覆盖
  const [loadingMeta, setLoadingMeta] = useState(false);
  const [clearingMeta, setClearingMeta] = useState(false);
  // 长上下文开关（kv trae_long_context，仅 Trae 池；与 Qoder 页的上下文长度互不影响）：
  // 已开启模型的 canonical id 集合；null = 未加载（开关禁用，避免基于空表误操作）
  const [longCtx, setLongCtx] = useState<Set<string> | null>(null);
  const [savingLongCtx, setSavingLongCtx] = useState<string | null>(null);
  // 在途镜像 ref（审查修复）：loadModels 的整表回填不得回退在途 toggle 的函数式回填
  // ——state 闭包值在 useCallback 中恒为挂载时旧值，守卫须读 ref 实时值
  const savingLongCtxRef = useRef<string | null>(null);
  // Trae 池保留积分（issue #91 per-pool 化，移植 main a64f0157）双 state：
  // traeReserveCredits = 编辑态（null = 未改动，跟随全局）；traeReserveExplicit =
  // 后端落库显式值快照（回显与指标卡口径）；reserveCreditsGlobal = 全局默认值
  //（dispatch_policy.reserve_credits，仅作回显兜底与文案提示）
  const [traeReserveCredits, setTraeReserveCredits] = useState<number | null>(null);
  const [traeReserveExplicit, setTraeReserveExplicit] = useState<number | null>(null);
  const [reserveCreditsGlobal, setReserveCreditsGlobal] = useState<number | null>(null);
  // 保留积分编辑脏标记（三轮审查修复 M-1）：savePool 保存窗口（poolList/reset 网络
  // 往返，可达数百 ms）内用户继续编辑输入框时置位——此后到达的回读/复位响应不得
  // 覆盖编辑态（未保存的新编辑优先于 DB 旧值）。onChange 置位、保存发起前清零；
  // 闭包态比较（=== 自身）感知不到窗口内编辑，必须走 ref 实时值
  const traeReserveDirtyRef = useRef(false);
  // 快照序号（审查修复 TOCTOU）：toggle 落库成功时递增，使「先发出、toggle 落库
  // 后才返回」的旧整表快照失效——ref 镜像只覆盖「快照返回时 toggle 在途」，
  // 不覆盖该反向时序（快照返回时 ref 已清空，旧值会覆盖刚勾选的项）
  const longCtxSeq = useRef(0);

  useEffect(() => {
    void refreshAccounts();
    void loadPool();
    void refreshStatus();
    void loadGroups();
    void loadTodayUsage();
    void loadUsage30();
    void loadModels();
    api.apiServer
      .dispatchPolicyGet()
      .then((p) => setReserveCreditsGlobal(p.reserve_credits))
      .catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshAccounts]);

  // 当日用量（query_recent 含今日；仅用于「活跃账号」指标）
  const loadTodayUsage = useCallback(async () => {
    try {
      setUsage(await api.apiServer.usageStats(1));
    } catch {
      /* 加载失败按无数据处理 */
    }
  }, []);

  // 近 30 天四池用量（T12d：网关请求趋势堆叠柱状图数据源）
  const loadUsage30 = useCallback(async () => {
    try {
      const [trae, wb, custom, qoder] = await Promise.all([
        api.apiServer.usageStats(30),
        api.apiServer.wbUsageStats(30),
        api.apiServer.customUsageStats(30),
        api.apiServer.qoderUsageStats(30),
      ]);
      setUsage30({ trae, wb, custom, qoder });
    } catch {
      setUsage30(null);
    }
  }, []);

  // 统一模型目录：过滤 sources 含 Trae 池的条目（§6.1，聚合视图实时派生）
  const loadModels = useCallback(
    async (manual = false) => {
      setLoadingModels(true);
      try {
        const list = await withMinDelay(api.apiServer.unifiedModels(), 250);
        setModels(list.filter((m) => m.sources.some((s) => s.pool === 'trae')));
        // 长上下文开关随目录刷新（失败保留旧值，不影响目录展示）；
        // 在途 toggle 期间跳过整表覆盖（审查修复：防旧快照回退刚勾选的项）；
        // 快照发起时记录序号，返回时若期间已有 toggle 落库则本次快照作废（TOCTOU）
        const lcSeq = longCtxSeq.current;
        const lc = await api.apiServer.traeLongContextList().catch(() => null);
        if (lc && lcSeq === longCtxSeq.current)
          setLongCtx((prev) => (savingLongCtxRef.current ? prev : new Set(lc.enabled)));
        else if (lc === null && longCtx === null)
          // 审查 Low：首次加载失败时开关列整列禁用（longCtx===null），静默禁用
          // 让用户无从知晓原因 → 提示一次；已有旧值的手动刷新失败不打扰
          toast('error', '长上下文开关状态加载失败，开关暂不可用');
      } catch {
        // 初始化失败静默保留空列表；手动点击刷新失败需给出提示
        if (manual) toast('error', '加载模型目录失败，请重试');
      } finally {
        setLoadingModels(false);
      }
    },
    [toast, longCtx],
  );

  // 同步官网模型（models_sync 沿用现有调用）；L1 人工覆盖层不受同步影响
  const syncModels = async () => {
    if (syncingModels) return;
    setSyncingModels(true);
    try {
      await withMinDelay(api.apiServer.modelsSync(), 500);
      toast('success', '官网模型已同步（人工维护值不受影响）');
      await loadModels();
    } catch (err) {
      toast('error', `同步官网模型失败：${String(err).slice(0, 120)}`);
    } finally {
      setSyncingModels(false);
    }
  };

  /** F-83（issue #174）：模型目录逐行复制 base_url / API Key / 模型名三字段片段 */
  const copyModelConfig = async (id: string) => {
    if (await copyText(buildModelCopySnippet(gatewayBaseUrl(), id))) {
      toast('success', `已复制 ${id} 的接入配置（接口地址 / API Key / 模型 ID）`);
    } else {
      toast('error', '复制失败');
    }
  };

  // Web 版网关常驻运行：无启停概念，仅轮询实时池状态
  // 轮询序号（审查 P2 竞态防护）：3s 轮询响应慢于间隔时两轮并发，后发先至的
  // 陈旧响应会覆盖新状态——仅当本轮仍是最新发起时才写 state
  const refreshSeq = useRef(0);
  // 池快照乱序守卫（与上者池状态轮询序号独立）：loadPool 与保存回读共用单调
  // 序号，后启动者使在途者失效（Buddy 页 M-3 同款）
  const poolLoadSeq = useRef(0);
  const refreshStatus = useCallback(async () => {
    const seq = ++refreshSeq.current;
    try {
      const ps = await api.apiServer.poolStatus();
      if (seq === refreshSeq.current) setPoolStatus(ps);
    } catch {
      /* ignore */
    }
  }, []);

  useEffect(() => {
    const id = setInterval(() => void refreshStatus(), 3000);
    return () => clearInterval(id);
  }, [refreshStatus]);

  const loadPool = async (manual = false) => {
    setRefreshingPool(true);
    const seq = ++poolLoadSeq.current;
    try {
      const pool = await withMinDelay(api.apiServer.poolList());
      // 乱序守卫：期间有更新的 loadPool/保存回读启动则本次作废（finally 照常收尾）
      if (seq !== poolLoadSeq.current) return;
      setPoolFile(pool);
      setEnabledUids(new Set(pool.enabled_uids));
      setPoolGroups(new Set(pool.group_ids ?? []));
      setPoolTags(new Set(pool.trae_tag_ids ?? []));
      setTraeEnabled(pool.trae_enabled ?? true);
      // per-pool 调度参数回显（缺省对齐后端 serde default：并发 1 / 池粘性 300s /
      // 会话粘性 1800s / 对冲 8s）
      setTraeAccountConcurrencyLimit(pool.trae_account_concurrency_limit ?? 1);
      setTraePoolStickyTtlSecs(pool.trae_pool_sticky_ttl_secs ?? 300);
      setTraeStickyTtlSecs(Math.max(60, pool.trae_sticky_ttl_secs ?? 1800));
      setTraeHedgeThresholdMs(pool.trae_hedge_threshold_ms ?? 8_000);
      // 保留积分阈值回显（issue #91 per-pool 化）：null = 跟随全局（回显全局生效值）
      setTraeReserveCredits(pool.trae_reserve_credits ?? null);
      setTraeReserveExplicit(pool.trae_reserve_credits ?? null);
      // 伪流式开关回显（issue #241）：失败置 null（置灰按默认关展示）
      api.apiServer
        .pseudoStreamSwitchesGet()
        .then((sw) => setTraePseudoEnabled(sw.trae))
        .catch(() => setTraePseudoEnabled(null));
    } catch {
      // 初始化加载失败静默保留空列表；手动点击刷新失败需给出提示
      // （过期请求不弹：已被更新加载/保存回读取代的失败属背景噪声）
      if (manual && seq === poolLoadSeq.current) toast('error', '加载账号池失败，请重试');
    } finally {
      // 仅当前序号才收 refreshingPool（过期请求早退时不抢最新请求的进行中态）
      if (seq === poolLoadSeq.current) setRefreshingPool(false);
    }
  };

  // 分组列表（供账号池分组筛选使用）+ 共享标签定义（标签筛选 chips）
  const loadGroups = async () => {
    try {
      setGroups(await api.groups.list());
    } catch {
      /* 保留空列表 */
    }
    try {
      setTagDefs(await api.tags.list());
    } catch {
      /* 保留空列表 */
    }
  };

  // 分组筛选实时预览（T10）：按当前勾选 + 所选分组即时计算将纳入池中的账号，
  // 让「点选分组」有立即可见的过滤反馈（保存后热重载即时生效，无需重启 API 服务）。
  // P2 补齐：标签筛选与分组合取交集（D5），预览与灰显同后端装配语义一致
  const groupUidSets = useMemo(
    () => groups.map((g) => ({ id: g.id, uids: new Set(g.uids ?? []) })),
    [groups],
  );
  const tagUidSets = useMemo(
    () => tagDefs.map((t) => ({ id: t.id, uids: new Set(t.uids ?? []) })),
    [tagDefs],
  );
  // 判断账号在当前分组∩标签筛选下是否参与调度（D5：组空=不限组，标签空=不限标签）
  const inPoolFilter = (uid: string) =>
    (poolGroups.size === 0 || groupUidSets.some((g) => poolGroups.has(g.id) && g.uids.has(uid))) &&
    (poolTags.size === 0 || tagUidSets.some((t) => poolTags.has(t.id) && t.uids.has(uid)));
  const poolPreview = useMemo(() => {
    if (poolGroups.size === 0 && poolTags.size === 0) {
      return { inPool: enabledUids.size, excluded: 0 };
    }
    let inPool = 0;
    let excluded = 0;
    for (const uid of enabledUids) {
      if (inPoolFilter(uid)) inPool += 1;
      else excluded += 1;
    }
    return { inPool, excluded };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabledUids, poolGroups, groupUidSets, poolTags, tagUidSets]);

  const clearAllCooldowns = async () => {
    setClearingCooldowns(true);
    try {
      const cleared = await withMinDelay(api.accounts.cooldownClearAll());
      if (cleared > 0) {
        toast('success', `已清除 ${cleared} 个账号的冷却状态`);
        void refreshStatus();
      } else {
        toast('info', '当前无冷却中的账号');
      }
    } catch (err) {
      toast('error', `清除冷却失败：${String(err)}`);
    } finally {
      setClearingCooldowns(false);
    }
  };

  const toggleUid = (uid: string) => {
    setEnabledUids((prev) => {
      const next = new Set(prev);
      if (next.has(uid)) next.delete(uid);
      else next.add(uid);
      return next;
    });
  };

  // ---- Trae 池伪流式开关（issue #241）：乐观更新 + 失败回滚，即时生效且持久化 ----
  const toggleTraePseudo = async (enabled: boolean) => {
    const prev = traePseudoEnabled;
    setTraePseudoEnabled(enabled);
    try {
      await api.apiServer.pseudoStreamSwitchSet('trae', enabled);
      toast('success', `已${enabled ? '开启' : '关闭'}Trae 池伪流式（即时生效，重启保留）`);
    } catch (err) {
      // 条件回滚（对齐 Buddy 页范式）：快速连点+失败时陈旧 prev 不覆盖新状态
      setTraePseudoEnabled((cur) => (cur === enabled ? prev : cur));
      toast('error', `切换伪流式开关失败：${String(err)}`);
    }
  };

  const savePool = async () => {
    // 池配置未加载时禁止保存：enabledUids/poolGroups/poolTags 依赖 poolList 快照，
    // poolFile=null（加载失败）时 state 保持空集，保存会把 Trae 池成员与
    // 分组/标签筛选全部清空（与 Buddy/Qoder 页同款防护）
    if (!poolFile) {
      toast('error', '配置未加载，无法保存（请先刷新重试）');
      return;
    }
    setSavingPool(true);
    try {
      // 调度策略已收口至全局 API 管理「调度策略中心」，本页只保存成员/分组/本池开关
      // 与 Trae 池专属调度参数（未传字段后端保留原值，保存后运行中热生效）
      await withMinDelay(
        api.apiServer.poolSet([...enabledUids], undefined, [...poolGroups], {
          traeEnabled,
          traeTagIds: [...poolTags],
          traeAccountConcurrencyLimit: traeAccountConcurrencyLimit,
          traePoolStickyTtlSecs: traePoolStickyTtlSecs,
          traeStickyTtlSecs,
          traeHedgeThresholdMs,
          traeReserveCredits,
        }),
      );
      // 保留积分显式值快照同步：保存成功后回读 DB 真值（审查 L-1：编辑态闭包值
      // 在保存进行中被继续编辑/刷新时会错位，回读落库真值与 Buddy 页回读范式同源）。
      // 三轮审查修复 M-1：编辑态守卫走 traeReserveDirtyRef 实时值——原实现的
      // `traeReserveCredits === editAtSave` 是闭包值与自身比较恒真死代码，保存窗口
      // （poolList 网络往返）内用户对输入框的新编辑会被回读的 DB 旧值顶掉。
      // onChange 置脏、保存发起前清零：窗口内编辑 → 守卫生效，只更新显式值快照
      traeReserveDirtyRef.current = false;
      try {
        const pf = await api.apiServer.poolList();
        setTraeReserveExplicit(pf.trae_reserve_credits ?? null);
        if (!traeReserveDirtyRef.current) {
          // 保存窗口内未继续编辑：编辑态与快照一并同步为 DB 真值
          setTraeReserveCredits(pf.trae_reserve_credits ?? null);
        }
        // 清空（编辑态 null）但 DB 显式值仍在位：pool_set 的 None = 保留原值清不掉
        // ——追加 poolReserveReset 真清除（显式 reset 入口），否则 UI 显示跟随全局
        // 而旧显式值仍生效。reset 失败仅提示，不影响本次保存成功的其余字段。
        // 编辑态守卫同上走 dirty ref（reset 二段网络窗口内编辑不被覆盖）
        if (traeReserveCredits === null && pf.trae_reserve_credits != null) {
          const g = await api.apiServer.poolReserveReset('trae');
          if (!traeReserveDirtyRef.current) setTraeReserveCredits(null);
          setTraeReserveExplicit(null);
          setReserveCreditsGlobal(g);
          toast('success', `Trae 池保留积分显式值已清除，恢复跟随全局（当前全局 ${g}）`);
        }
      } catch (err) {
        toast('error', `保留积分显式值同步失败（其余配置已保存）：${String(err)}`);
      }
      // 保存成功后回读池文件快照（docker 批审查修复，H-3/M-3 同款）：pool_set 内部
      // 会归一化部分字段，页面持有的 poolFile 快照可能与落库值出现偏差；失败不阻塞
      // 保存结果，下次刷新自愈
      // 回读纳 poolLoadSeq 守卫：与并发 loadPool 乱序 resolve 时旧快照不得
      // 覆盖新快照（poolFile 是下次保存整包 payload 的来源）；乱序丢弃后由
      // 下次带守卫的 loadPool 自愈
      const rseq = ++poolLoadSeq.current;
      try {
        const pf = await api.apiServer.poolList();
        if (rseq === poolLoadSeq.current) {
          setPoolFile(pf);
          setTraeReserveExplicit(pf.trae_reserve_credits ?? null);
        }
      } catch {
        /* 快照同步失败不阻塞保存结果，下次刷新自愈 */
      } finally {
        // 审查修复（loading 永挂）：回读发起即令在途 loadPool 过期，其 finally
        // 守卫（seq!==current 不收口）会跳过收 refreshingPool——若回读是最新
        // 发起者且无人再触发 loadPool（刷新按钮已被 refreshingPool 禁用），进行
        // 中态永挂；此处「回读仍是最新发起者」时兜底收口（已被更新的加载取代时
        // 不抢，交给最新者收口）
        if (rseq === poolLoadSeq.current) setRefreshingPool(false);
      }
      toast('success', `账号池已更新（Trae 池${traeEnabled ? '启用' : '停用'}，服务运行中即时生效）`);
    } catch (err) {
      toast('error', `保存账号池失败：${String(err)}`);
    } finally {
      setSavingPool(false);
    }
  };

  // ---- 长上下文开关（仅 Trae 池，勾选即保存、对下一请求生效） ----
  // 以后端返回的生效状态回填；失败保持原勾选状态并提示
  const toggleLongCtx = async (model: string, enabled: boolean) => {
    const id = model.trim().toLowerCase();
    setSavingLongCtx(id);
    savingLongCtxRef.current = id;
    try {
      const on = await withMinDelay(api.apiServer.traeLongContextSet(model, enabled), 250);
      // 快照序号失效 + 主动重拉（对齐 Qoder onSaved 模式）：服务端已按本次 toggle
      // 变更，发出早于此刻的整表快照不再可信（TOCTOU）；重拉携带新序号，仅应用
      // 最后一次请求结果，失败保留函数式回填值
      const seq = ++longCtxSeq.current;
      setLongCtx((prev) => {
        const next = new Set(prev ?? []);
        if (on) next.add(id);
        else next.delete(id);
        return next;
      });
      // 后台对齐全表：快照期其他端的外部变更随即收敛（守卫语义与 loadModels 一致：
      // 序号已被更新一次的请求作废、期间有在途 toggle 则跳过整表覆盖）
      void api.apiServer
        .traeLongContextList()
        .then((lc) => {
          if (seq === longCtxSeq.current)
            setLongCtx((prev) => (savingLongCtxRef.current ? prev : new Set(lc.enabled)));
        })
        .catch(() => {});
      toast('success', on ? `${model} 已开启长上下文` : `${model} 已恢复跟随上游`);
    } catch (e) {
      toast('error', `保存失败：${String(e)}`);
    } finally {
      setSavingLongCtx(null);
      savingLongCtxRef.current = null;
    }
  };

  // ---- 模型元数据编辑（L1 覆盖层） ----

  // 打开弹框：回显 L1 人工值（metaGet 读取 data/trae_model_meta.json，跨会话可回显）；
  // 读取失败时全表单留空 = 交由下层兜底（绝不把聚合值当人工值回填，区分 L1 与 L2-L4，§6.1）。
  // editReqRef 自增序号令牌：每次 openEdit 产生唯一序号，仅最后一次请求回填——
  // 防止快速连点/同一模型快速重开时慢响应覆盖新弹框（按 id 判重无法区分同一模型的两次请求）。
  // 表单字段在 metaGet 返回前同步清空并禁用编辑（issue #146）：弹框关闭时 state 不清空，
  // 残留的上一个模型输入值会在下次打开时被误显示/误保存，且回填不能覆盖用户已输入内容。
  const editReqRef = useRef(0);
  const openEdit = async (m: UnifiedModel) => {
    editReqRef.current += 1;
    const reqSeq = editReqRef.current;
    setEditing(m);
    setLoadingMeta(true);
    // 先同步清空全部表单字段（而非等 metaGet 返回才回填）
    setFLabel('');
    setFRate('');
    setFEfforts(new Set());
    setFContext('');
    setFMaxTokens('');
    setFImage('');
    setFEnabled('');
    const known = await api.apiServer.metaGet(m.id).catch(() => null);
    if (editReqRef.current !== reqSeq) return;
    setLoadingMeta(false);
    setFLabel(known?.label ?? '');
    setFRate(known?.rate != null ? String(known.rate) : '');
    setFEfforts(new Set(known?.efforts ?? []));
    setFContext(known?.context_length != null ? String(known.context_length) : '');
    setFMaxTokens(known?.max_tokens != null ? String(known.max_tokens) : '');
    setFImage(
      known?.supports_image === true ? 'true' : known?.supports_image === false ? 'false' : '',
    );
    setFEnabled(known?.enabled === true ? 'true' : known?.enabled === false ? 'false' : '');
  };

  const saveMeta = async () => {
    if (!editing) return;
    const rate = numOrNull(fRate);
    const context = numOrNull(fContext);
    const maxTokens = numOrNull(fMaxTokens);
    if (Number.isNaN(rate) || Number.isNaN(context) || Number.isNaN(maxTokens)) {
      toast('error', '数值字段格式不正确，请检查倍率 / 上下文 / max_tokens');
      return;
    }
    const selectedEfforts = EFFORT_OPTIONS.filter((e) => fEfforts.has(e));
    const meta: TraeModelMeta = {
      label: fLabel.trim() || null,
      rate,
      // 未勾选任何有效档位 = 未设置（交由下层推断），不落空数组
      efforts: selectedEfforts.length > 0 ? selectedEfforts : null,
      context_length: context,
      max_tokens: maxTokens,
      supports_image: fImage === '' ? null : fImage === 'true',
      enabled: fEnabled === '' ? null : fEnabled === 'true',
    };
    setSavingMeta(true);
    try {
      await withMinDelay(api.apiServer.metaSet(editing.id, meta), 300);
      toast('success', `已保存 ${editing.id} 人工元数据（L1 覆盖，聚合即时生效）`);
      setEditing(null);
      await loadModels();
    } catch (err) {
      toast('error', `保存失败：${String(err)}`);
    } finally {
      setSavingMeta(false);
    }
  };

  // 清除人工值 → 恢复自动来源链（L2 官网同步 > L3 文档参考 > L4 名称推断）
  const clearMeta = async () => {
    if (!editing) return;
    setClearingMeta(true);
    try {
      await withMinDelay(api.apiServer.metaClear(editing.id), 300);
      toast('success', `已清除 ${editing.id} 人工元数据，恢复自动来源`);
      setEditing(null);
      await loadModels();
    } catch (err) {
      toast('error', `清除失败：${String(err)}`);
    } finally {
      setClearingMeta(false);
    }
  };

  const poolCount = enabledUids.size;

  // 池指标（§6.1）：可用 = 健康且未冷却且积分维度可调度（网关常驻，实时可得）；
  // 活跃 = 当日被调度使用；池内 = enabled_uids
  // issue #237 口径对齐：调度预检（pool::selectable）除 cooling/disabled 外还排除
  // 零积分 / 积分过期 / 剩余积分 ≤ 保留阈值的账号——旧口径只看 cooling/disabled，
  // 整池被「账号保持剩余积分」排除时指标卡仍显示 3 个「可被调度选中」，与实际
  // 路由到其他池的事实矛盾。credits=null（快照缺失 fail-open）按可选计；
  // 快照新鲜度前端不可知（陈旧快照后端 fail-open 仍调度），故 hint 注明以
  // 网关调度预检为准。时间戳单位：后端 Unix 秒 → 前端比较乘 1000
  // 审查 Low 修复：硬冷却（积分耗尽·次日 04:00 恢复）与保留积分暂停是两种
  // 归因（排障动作不同），分开计数——混入同一 hint 会把「次日自动恢复」
  // 误说成「调低阈值或补积分」
  const todayKey = new Date().toLocaleDateString('sv-SE');
  // Trae 池保留积分生效值（issue #91 per-pool 化）：编辑中用编辑态，否则显式值
  // 快照优先，未设置跟随全局（与后端 effective_reserve 同口径）
  const traeReserveEffective =
    traeReserveCredits ?? traeReserveExplicit ?? reserveCreditsGlobal ?? 50;
  const creditBlocked = (p: PoolStatus): boolean =>
    p.credits != null &&
    (p.credits <= 0 ||
      p.credits <= traeReserveEffective ||
      (p.credits_expire_at != null && p.credits_expire_at > 0 && p.credits_expire_at * 1000 < Date.now()));
  const hardCreditCount = poolStatus.filter((p) => !p.cooling && !p.disabled && !p.sync_disabled && p.hard_credit === true).length;
  const reserveBlockedCount = poolStatus.filter(
    (p) => !p.cooling && !p.disabled && !p.sync_disabled && p.hard_credit !== true && creditBlocked(p),
  ).length;
  const availableCount = poolStatus.filter(
    (p) => !p.cooling && !p.disabled && !p.sync_disabled && p.hard_credit !== true && !creditBlocked(p),
  ).length;
  // 异常账号 hint 片段（保留积分暂停 / 硬冷却两归因分行拼接，均无则空串）
  const availabilityHint = [
    reserveBlockedCount > 0
      ? `另有 ${reserveBlockedCount} 个账号剩余积分 ≤ 保留阈值(${traeReserveEffective})被暂停调度——调低「账号保留剩余积分」或补积分后恢复`
      : '',
    hardCreditCount > 0
      ? `另有 ${hardCreditCount} 个账号积分耗尽进入硬冷却（次日 04:00 自动恢复）`
      : '',
  ]
    .filter(Boolean)
    .join('；');
  const activeToday =
    usage.find((d) => d.date === todayKey)?.accounts.filter((a) => a.requests > 0).length ?? 0;

  // 近 30 天四池堆叠数据（T12d）：四池用量按日合并，自然日序列补 0 保持 X 轴连续
  const usage30Data = useMemo(() => {
    if (!usage30) return null;
    const map = new Map<string, { trae: number; wb: number; custom: number; qoder: number }>();
    const add = (arr: UsageDayView[], key: 'trae' | 'wb' | 'custom' | 'qoder') =>
      arr.forEach((d) => {
        const rec = map.get(d.date) ?? { trae: 0, wb: 0, custom: 0, qoder: 0 };
        rec[key] += d.total_requests;
        map.set(d.date, rec);
      });
    add(usage30.trae, 'trae');
    add(usage30.wb, 'wb');
    add(usage30.custom, 'custom');
    add(usage30.qoder, 'qoder');
    const out: { label: string; trae: number; wb: number; custom: number; qoder: number }[] = [];
    for (let i = 29; i >= 0; i--) {
      const d = new Date(Date.now() - i * 86400000);
      const key = `${d.getFullYear()}-${`${d.getMonth() + 1}`.padStart(2, '0')}-${`${d.getDate()}`.padStart(2, '0')}`;
      const rec = map.get(key) ?? { trae: 0, wb: 0, custom: 0, qoder: 0 };
      out.push({ label: key.slice(5), trae: rec.trae, wb: rec.wb, custom: rec.custom, qoder: rec.qoder });
    }
    return out;
  }, [usage30]);
  const usage30Total =
    usage30Data?.reduce((s, d) => s + d.trae + d.wb + d.custom + d.qoder, 0) ?? 0;
  const hasUsage30 =
    usage30Data?.some((d) => d.trae + d.wb + d.custom + d.qoder > 0) ?? false;

  // 账号池仅展示/可选有通用积分的账号（本服务消耗通用积分，零积分账号无法服务请求）
  const poolAccounts = useMemo(
    () => accounts.filter((a) => (a.general_credits ?? 0) > 0),
    [accounts],
  );
  const totalGeneral = useMemo(
    () => accounts.reduce((s, a) => s + (a.general_credits ?? 0), 0),
    [accounts],
  );

  // 输入框通用样式（沿用页面表单惯例）
  const inputCls =
    'h-7 w-full rounded-md border border-slate-200 bg-white px-2 text-xs text-slate-700 outline-none focus:border-brand-400 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200';
  // 元数据编辑弹框专用：metaGet 回填期间输入禁用并降透明度提示（issue #146）
  const metaInputCls = loadingMeta ? `${inputCls} opacity-60` : inputCls;

  return (
    <div>
      <PageHeader
        title="Trae · 资源调度"
        desc="服务资源池管理 · 账号调度与模型目录 · 资源提供给API网关使用"
        actions={
          <button className="btn-outline" onClick={() => void refreshStatus()}>
            <RefreshCw size={15} /> 刷新
          </button>
        }
      />

      {/* 积分体系说明（资源级） */}
      <div className="rounded-xl border border-amber-300/70 bg-amber-50/80 px-3.5 py-2.5 dark:border-amber-700/40 dark:bg-amber-900/10">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs font-semibold text-amber-800 dark:text-amber-200">积分体系说明</span>
          <span className="rounded bg-amber-200 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:bg-amber-700/50 dark:text-amber-100">本服务消耗通用积分</span>
        </div>
        <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-slate-500 dark:text-zinc-400">
          <span>
            Trae 通用积分（product_id 208）：签到 / 活动获取，各模型按倍率消耗；账号池轮换消耗各账号积分，冷却与禁用规则同现有实现。上游接口{' '}
            <code className="font-mono text-amber-700 dark:text-amber-300">llm_utils_chat</code>，明文 JSON。
          </span>
          <span className="ml-auto">
            当前全部账号通用积分总余额：
            <span className="font-bold tabular-nums text-amber-700 dark:text-amber-300">
              {totalGeneral.toLocaleString('zh-CN', { maximumFractionDigits: 0 })}
            </span>
          </span>
        </div>
      </div>

      {/* 池指标行 */}
      <div className="mt-5 grid grid-cols-3 gap-3">
        <StatCard
          label="可用账号数"
          value={availableCount}
          tone="green"
          hint={
            availabilityHint
              ? `健康且未冷却；${availabilityHint}（以网关调度预检为准）`
              : '健康且未冷却，可被调度选中'
          }
        />
        <StatCard
          label="活跃账号"
          value={activeToday}
          tone="blue"
          hint="当日被调度使用过的账号"
        />
        <StatCard
          label="池内账号"
          value={poolCount}
          tone="violet"
          hint="已选入轮转池的账号数（enabled_uids）"
        />
      </div>

      {/* 近 30 天网关请求趋势（T12d：四池堆叠柱状图，无请求日补 0 保持 X 轴连续） */}
      {usage30Data && hasUsage30 && (
        <div className="mt-5 card p-5">
          <div className="mb-4 flex flex-wrap items-center justify-between gap-2">
            <h3 className="font-medium">近 30 天网关请求趋势</h3>
            <div className="flex flex-wrap items-center gap-3 text-xs text-slate-400">
              <span className="flex items-center gap-1">
                <span className="inline-block h-2 w-2 rounded-full" style={{ background: '#6366f1' }} />
                Trae 池
              </span>
              <span className="flex items-center gap-1">
                <span className="inline-block h-2 w-2 rounded-full" style={{ background: '#f59e0b' }} />
                Buddy 池
              </span>
              <span className="flex items-center gap-1">
                <span className="inline-block h-2 w-2 rounded-full" style={{ background: '#10b981' }} />
                自定义模型
              </span>
              <span className="flex items-center gap-1">
                <span className="inline-block h-2 w-2 rounded-full" style={{ background: '#06b6d4' }} />
                Qoder 池
              </span>
              <span className="tabular-nums">合计 {usage30Total.toLocaleString()} 次</span>
            </div>
          </div>
          <div className="h-56">
            <ResponsiveContainer>
              <BarChart data={usage30Data} margin={{ top: 8, right: 16, left: 0, bottom: 4 }}>
                <CartesianGrid
                  strokeDasharray="3 3"
                  stroke={isDark ? '#3f3f46' : '#e2e8f0'}
                  opacity={0.25}
                  vertical={false}
                />
                <XAxis
                  dataKey="label"
                  tick={{ fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' }}
                  axisLine={{ stroke: isDark ? '#3f3f46' : '#e2e8f0' }}
                  tickLine={false}
                  interval={4}
                />
                <YAxis
                  tick={{ fontSize: 11, fill: isDark ? '#a1a1aa' : '#94a3b8' }}
                  axisLine={false}
                  tickLine={false}
                  width={48}
                  allowDecimals={false}
                />
                <Tooltip
                  cursor={{ fill: isDark ? 'rgba(255,255,255,0.05)' : 'rgba(0,0,0,0.04)' }}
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
                <Bar dataKey="trae" name="Trae 池" stackId="pool" fill="#6366f1" />
                <Bar dataKey="wb" name="Buddy 池" stackId="pool" fill="#f59e0b" />
                <Bar dataKey="custom" name="自定义模型" stackId="pool" fill="#10b981" />
                <Bar dataKey="qoder" name="Qoder 池" stackId="pool" fill="#06b6d4" />
              </BarChart>
            </ResponsiveContainer>
          </div>
        </div>
      )}

      <div className="mt-5 grid grid-cols-1 items-stretch gap-5 lg:grid-cols-2">
        {/* 账号池选择（资源级，现有功能原样迁移） */}
        <div className="card flex flex-col p-5">
          <div className="mb-4 flex items-center justify-between">
            <div className="flex items-center gap-2">
              <Activity size={18} className="text-brand-500" />
              <h2 className="text-sm font-semibold text-slate-800 dark:text-zinc-100">
                账号池选择
              </h2>
            </div>
            <div className="flex items-center gap-2">
              <button
                className="btn-ghost flex items-center gap-1 text-xs"
                onClick={() => setCooldownConfirm(true)}
                disabled={clearingCooldowns}
                title="清除所有账号的冷却状态"
              >
                <Eraser size={13} className={clearingCooldowns ? 'animate-pulse' : ''} />
                {clearingCooldowns ? '清除中…' : '清除冷却'}
              </button>
              <button
                className="btn-ghost flex items-center gap-1 text-xs"
                onClick={() => void loadPool(true)}
                disabled={refreshingPool}
              >
                <RefreshCw size={13} className={refreshingPool ? 'animate-spin' : ''} />
                {refreshingPool ? '刷新中…' : '刷新'}
              </button>
              {poolAccounts.length > 0 && (
                <button
                  className="btn-ghost flex items-center gap-1 text-xs"
                  onClick={() => void savePool()}
                  disabled={savingPool || reserveResetSaving}
                  title="保存账号池"
                >
                  <Save size={13} className={savingPool ? 'animate-pulse' : ''} />
                  {savingPool ? '保存中…' : '保存'}
                </button>
              )}
            </div>
          </div>

          {poolAccounts.length === 0 ? (
            <p className="flex-1 py-8 text-center text-sm text-slate-400">
              暂无含通用积分的账号，请先签到或刷新积分后重试
            </p>
          ) : (
            <>
              {/* 分组筛选（T10，保存后热重载即时生效）；本池开关移入下方「资源开关与调度参数」面板；
                  调度策略已收口至全局 API 管理调度策略中心 */}
              <div className="mb-3 space-y-2 rounded-lg bg-slate-50 p-3 dark:bg-zinc-800/50">
                {groups.length > 0 && (
                  <div className="flex items-start gap-2">
                    <label className="shrink-0 pt-1 text-xs text-slate-500 dark:text-zinc-400">
                      分组筛选
                    </label>
                    <div className="flex flex-1 flex-wrap gap-1">
                      {groups.map((g) => {
                        const active = poolGroups.has(g.id);
                        return (
                          <button
                            key={g.id}
                            type="button"
                            className={`rounded-full border px-2 py-0.5 text-xs transition ${
                              active
                                ? 'border-brand-400 bg-brand-50 text-brand-700 dark:border-brand-500 dark:bg-brand-500/15 dark:text-brand-300'
                                : 'border-slate-200 text-slate-500 hover:border-slate-300 dark:border-zinc-700 dark:text-zinc-400 dark:hover:border-zinc-600'
                            }`}
                            onClick={() =>
                              setPoolGroups((prev) => {
                                const next = new Set(prev);
                                if (next.has(g.id)) next.delete(g.id);
                                else next.add(g.id);
                                return next;
                              })
                            }
                          >
                            {g.name}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}
                <p className="text-xs text-slate-400 dark:text-zinc-500">
                  分组筛选作用于网关取号范围，保存后即时生效；不选分组 = 全部参与。
                  池间节点链请在全局 API 管理「资源总览 → 调度策略中心」配置；池内取号策略沿用已有配置。
                </p>
                {/* 标签筛选（P2 需求④）：与分组合取交集（D5）；标签在「账号管理 → 标签管理」维护 */}
                {(tagDefs.length > 0 || poolTags.size > 0) && (
                  <div className="flex items-start gap-2">
                    <label className="shrink-0 pt-1 text-xs text-slate-500 dark:text-zinc-400">标签筛选</label>
                    <div className="flex flex-1 flex-wrap gap-1">
                      {tagDefs.map((t) => {
                        const active = poolTags.has(t.id);
                        return (
                          <button
                            key={t.id}
                            type="button"
                            className={`rounded-full border px-2 py-0.5 text-xs transition ${
                              active
                                ? 'border-teal-400 bg-teal-50 text-teal-700 dark:border-teal-500 dark:bg-teal-500/15 dark:text-teal-300'
                                : 'border-slate-200 text-slate-500 hover:border-slate-300 dark:border-zinc-700 dark:text-zinc-400 dark:hover:border-zinc-600'
                            }`}
                            onClick={() =>
                              setPoolTags((prev) => {
                                const next = new Set(prev);
                                if (next.has(t.id)) next.delete(t.id);
                                else next.add(t.id);
                                return next;
                              })
                            }
                          >
                            {t.name}
                          </button>
                        );
                      })}
                      {poolTags.size > 0 && (
                        <span className="pt-0.5 text-xs text-slate-400">
                          与分组筛选取交集（同时满足分组与标签的账号才参与调度）
                        </span>
                      )}
                    </div>
                  </div>
                )}
                {/* 筛选预览（分组/标签任一生效时展示；标签单独生效也要可见） */}
                {(poolGroups.size > 0 || poolTags.size > 0) && (
                  <div className="flex flex-wrap items-center gap-x-2">
                    <span className="text-xs text-slate-400">
                      将纳入 {poolPreview.inPool} 个账号
                      {poolPreview.excluded > 0 &&
                        `，${poolPreview.excluded} 个筛选外账号不参与调度`}
                    </span>
                    {poolPreview.inPool === 0 && (
                      <span className="text-xs font-medium text-amber-600 dark:text-amber-400">
                        当前分组/标签组合展开为空集：保存后无可取号账号
                      </span>
                    )}
                  </div>
                )}
                <p className="text-xs text-slate-400 dark:text-zinc-500">
                  分组筛选作用于网关取号范围，保存后即时生效；不选分组 = 全部参与。
                  池间节点链请在全局 API 管理「资源总览 → 调度策略中心」配置；池内取号策略沿用已有配置。
                </p>
              </div>

              <div className="mb-3 flex items-center gap-2">
                <button
                  className="text-xs text-brand-600 hover:underline dark:text-brand-400"
                  onClick={() =>
                    setEnabledUids(new Set(poolAccounts.map((a) => a.user_id)))
                  }
                >
                  全选
                </button>
                <span className="text-slate-300">|</span>
                <button
                  className="text-xs text-brand-600 hover:underline dark:text-brand-400"
                  onClick={() => setEnabledUids(new Set())}
                >
                  清空
                </button>
                <span className="ml-auto text-xs text-slate-400">
                  已选 {enabledUids.size} / {poolAccounts.length}
                </span>
              </div>

              {/* 不用 flex-1：两列 items-stretch 下 flex-1 会吃掉剩余高度，
                  账号少时列表与「资源开关与调度参数」之间被撑出大片空白；
                  自然高度让参数区块紧贴列表，账号增多时随流式布局自然下移 */}
              <div className="space-y-1">
                {poolAccounts.map((a) => {
                  const checked = enabledUids.has(a.user_id);
                  const poolItem = poolStatus.find((p) => p.uid === a.user_id);
                  const filteredOut = !inPoolFilter(a.user_id);
                  return (
                    <label
                      key={a.user_id}
                      className={`flex cursor-pointer items-center gap-3 rounded-lg px-3 py-2 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50 ${
                        filteredOut ? 'opacity-50' : ''
                      }`}
                    >
                      <input
                        type="checkbox"
                        className="h-4 w-4 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                        checked={checked}
                        onChange={() => toggleUid(a.user_id)}
                      />
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-sm font-medium text-slate-700 dark:text-zinc-200">
                          {a.name}
                        </div>
                        <div className="truncate text-xs text-slate-400">
                          {a.user_id}
                        </div>
                      </div>
                      <div className="flex shrink-0 items-center gap-2">
                        {filteredOut && <Badge tone="slate">筛选外</Badge>}
                        {(a.general_credits ?? 0) > 0 && (
                          <span className="text-xs tabular-nums text-slate-500 dark:text-zinc-400">
                            {(a.general_credits ?? 0).toFixed(0)} 通用积分
                          </span>
                        )}
                        {/* F-78 批次 3：refresh_token 生命周期徽标（失效账号同时被调度禁用）；
                            missing=无 refresh_token 的历史导入账号（issue #76 痛点②） */}
                        <RefreshTokenBadge
                          invalid={a.refresh_token_invalid}
                          fails={a.refresh_token_fails}
                          expiresAt={a.refresh_token_expires_at}
                          savedAt={a.auth_saved_at}
                          missing={!a.has_refresh_token}
                        />
                        {/* 运行时健康徽标：禁用/积分耗尽/冷却原因/零积分/在途·就绪（三池共用） */}
                        <PoolHealthBadges
                          s={poolItem}
                          running
                          tokenInvalid={a.refresh_token_invalid}
                          creditsFetchedAt={a.credits_fetched_at ?? null}
                        />
                      </div>
                    </label>
                  );
                })}
              </div>

              {/* 资源开关与调度参数（对齐 Buddy：与账号池选择同面板，共用右上角「保存」） */}
              <div className="mt-4 border-t border-slate-100 pt-3 dark:border-zinc-800">
                <div className="mb-2 flex items-center gap-2">
                  <ToggleLeft size={16} className="text-brand-500" />
                  <span className="text-sm font-medium">资源开关与调度参数</span>
                </div>
                <div className="mb-2">
                  {traeEnabled ? (
                    <Badge tone="green">上游已启用</Badge>
                  ) : (
                    <Badge tone="amber">上游未启用 — Trae 源模型将显式报错</Badge>
                  )}
                </div>
                <div className="space-y-1.5">
                  {/* 本池开关（每池自管：Trae 页管 trae_enabled） */}
                  <label className="flex cursor-pointer items-start gap-2.5 rounded-md px-1.5 py-1.5 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50">
                    <input
                      type="checkbox"
                      className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                      checked={traeEnabled}
                      onChange={(e) => setTraeEnabled(e.target.checked)}
                    />
                    <span className="min-w-0">
                      <span className="block text-xs text-slate-700 dark:text-zinc-200">启用 Trae 上游</span>
                      <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                        Trae 目录模型路由到 Trae 账号池，消耗各账号通用积分；
                        关闭后仅 Trae 源模型显式报错，Buddy/Qoder 不受影响
                      </span>
                    </span>
                  </label>
                </div>
                {/* 调度参数（Trae 池专属，与 Buddy/Qoder 互不共享）：数值热参数，保存即热生效 */}
                <div className="mt-4">
                  <div className="mb-2 flex items-center gap-2">
                    <Gauge size={15} className="text-brand-500" />
                    <span className="text-sm font-medium">调度参数</span>
                    <span className="text-xs text-slate-400">Trae 池专属 · 保存即热生效</span>
                  </div>
                  <div className="space-y-3 rounded-lg bg-slate-50 p-3 dark:bg-zinc-800/50">
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          账号并发上限
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          单账号在途请求数达到上限即让位其他账号（全部 busy 时取负载最小者）；
                          0 = 不限
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={0}
                          max={32}
                          step={1}
                          value={traeAccountConcurrencyLimit}
                          onChange={(e) =>
                            setTraeAccountConcurrencyLimit(
                              Math.max(0, Math.min(32, Number(e.target.value) || 0)),
                            )
                          }
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">并发</span>
                      </span>
                    </div>
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          池粘性 TTL
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          TTL 内同会话落同一账号（上游 KV cache 复用）；0 = 关闭
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={0}
                          max={3600}
                          step={30}
                          value={traePoolStickyTtlSecs}
                          onChange={(e) =>
                            setTraePoolStickyTtlSecs(
                              Math.max(0, Math.min(3600, Number(e.target.value) || 0)),
                            )
                          }
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">秒</span>
                      </span>
                    </div>
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          会话粘性 TTL
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          显式 conversationId / 消息指纹绑定账号的有效期（最小 60 秒，无独立关闭开关）
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={60}
                          max={86400}
                          step={60}
                          value={traeStickyTtlSecs}
                          onChange={(e) =>
                            setTraeStickyTtlSecs(
                              Math.max(60, Math.min(86400, Number(e.target.value) || 0)),
                            )
                          }
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">秒</span>
                      </span>
                    </div>
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          竞速对冲阈值
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          流式首字节超过该时长即向第二账号发对冲请求，先出首字者胜；
                          0 = 关闭（有效范围 1s–8s，与后端对齐）
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={0}
                          max={8000}
                          step={500}
                          value={traeHedgeThresholdMs}
                          onChange={(e) =>
                            setTraeHedgeThresholdMs(
                              Math.max(0, Math.min(8000, Number(e.target.value) || 0)),
                            )
                          }
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">ms</span>
                      </span>
                    </div>
                    {/* 账号保留剩余积分（issue #91 per-pool 化，移植 main a64f0157）：
                        编辑态为 null 时回显后端落库显式值，仍无显式值再回退全局 */}
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          账号保留剩余积分
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          剩余积分低于或等于该值的账号暂停参与 Trae 池调度；0 = 关闭
                          {traeReserveCredits === null && traeReserveExplicit === null && reserveCreditsGlobal !== null
                            ? `（未单独设置，当前跟随全局 ${reserveCreditsGlobal}）`
                            : ''}
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={0}
                          step={1}
                          value={traeReserveCredits ?? traeReserveExplicit ?? reserveCreditsGlobal ?? 50}
                          onChange={(e) => {
                            // 清空（全选删除）= 回置「跟随全局」而非误落 0（0 = 关闭本池
                            // 过滤，与「未设置」语义完全不同）：value 为空串时编辑态置 null，
                            // 显示回退全局值
                            setTraeReserveCredits(
                              e.target.value === '' ? null : Math.max(0, Math.round(Number(e.target.value) || 0)),
                            );
                            // 编辑置脏（三轮审查 M-1）：保存窗口内到达的回读/复位响应
                            // 不得覆盖本编辑（守卫读 ref 实时值）
                            traeReserveDirtyRef.current = true;
                          }}
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">积分</span>
                        {traeReserveExplicit !== null && (
                          <button
                            type="button"
                            className="text-[11px] text-slate-400 hover:text-brand-500 disabled:cursor-not-allowed disabled:opacity-50"
                            title="清除本池显式值，恢复跟随全局默认"
                            disabled={reserveResetSaving || savingPool}
                            onClick={() => {
                              void (async () => {
                                setReserveResetSaving(true);
                                try {
                                  const g = await api.apiServer.poolReserveReset('trae');
                                  setTraeReserveCredits(null);
                                  setTraeReserveExplicit(null);
                                  setReserveCreditsGlobal(g);
                                  toast('success', `Trae 池保留积分已恢复跟随全局（当前全局 ${g}）`);
                                } catch (err) {
                                  toast('error', `清除失败：${String(err)}`);
                                } finally {
                                  setReserveResetSaving(false);
                                }
                              })();
                            }}
                          >
                            恢复跟随全局
                          </button>
                        )}
                      </span>
                    </div>
                    {/* Trae 池伪流式（issue #241）：开启后客户端流式请求内部走 Trae
                        聚合管线，成功后合成 SSE 下发——流内 4054/断流/空完成全部可
                        无损换号重试，不再把上游错误透传给会话 */}
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          伪流式（断流自愈）
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          {traePseudoEnabled === null
                            ? '配置读取失败：已按默认（关闭）展示并置灰'
                            : '流式请求内部改走聚合管线，上游断流/瞬态报错可无损换号重试；状态已持久化，即时生效'}
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center">
                        <input
                          type="checkbox"
                          className="h-4 w-4 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                          checked={traePseudoEnabled ?? false}
                          disabled={traePseudoEnabled === null}
                          onChange={(e) => void toggleTraePseudo(e.target.checked)}
                        />
                      </span>
                    </div>
                  </div>
                </div>
                <p className="mt-3 text-xs text-slate-400 dark:text-zinc-500">
                  上方勾选与分组筛选决定 Trae 池取号范围（保存后即时生效）；
                  池间节点链在全局 API 管理「调度策略中心」配置；池内取号策略沿用已有配置。
                </p>
              </div>
            </>
          )}
        </div>

        {/* 模型目录（Trae）：统一目录聚合 Trae 源 + L1 人工元数据编辑 */}
        <div className="card flex flex-col p-5">
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Layers size={18} className="text-brand-500" />
              <h2 className="text-sm font-semibold text-slate-800 dark:text-zinc-100">
                模型目录（Trae）
              </h2>
              <span className="text-xs text-slate-400">{models.length} 个模型</span>
            </div>
            <div className="flex items-center gap-2">
              <button
                className="btn-outline flex items-center gap-1 text-xs"
                onClick={() => void syncModels()}
                disabled={syncingModels}
              >
                <Download size={13} className={syncingModels ? 'animate-spin' : ''} />
                {syncingModels ? '同步中…' : '同步官网模型'}
              </button>
              <button
                className="btn-ghost flex items-center gap-1 text-xs"
                onClick={() => void loadModels(true)}
                disabled={loadingModels}
              >
                <RefreshCw size={13} className={loadingModels ? 'animate-spin' : ''} />
                {loadingModels ? '刷新中…' : '刷新'}
              </button>
            </div>
          </div>

          <p className="mb-3 text-xs text-slate-400 dark:text-zinc-500">
            四层来源聚合：人工维护 &gt; 官网同步 &gt; 内置参考 &gt; 名称推断；未确定字段显示 —，名称带{' '}
            <span className="font-bold text-amber-500">*</span> 表示已人工维护（官网同步不覆盖）。
          </p>

          {models.length === 0 ? (
            <p className="flex-1 py-8 text-center text-sm text-slate-400">
              暂无模型数据 — 点击「同步官网模型」或「刷新」拉取统一目录
            </p>
          ) : (
            <div className="flex-1 overflow-x-auto">
              <table className="w-full text-sm">
                <thead>
                  <tr className="border-b border-slate-200 text-left text-xs text-slate-500 dark:border-zinc-700 dark:text-zinc-400">
                    <th className="pb-2 pr-3 font-medium">模型 ID</th>
                    <th className="pb-2 pr-3 font-medium">展示名</th>
                    <th className="pb-2 pr-3 font-medium">厂商</th>
                    <th className="pb-2 pr-3 text-right font-medium">倍率</th>
                    <th className="pb-2 pr-3 font-medium">思考档位</th>
                    <th
                      className="pb-2 pr-3 text-right font-medium"
                      title="上游默认档：未开启「长上下文」时实际使用的上下文长度。开启后改走 1M 档，本列数值不随开关变化"
                    >
                      默认上下文
                    </th>
                    <th
                      className="pb-2 pr-3 text-center font-medium"
                      title="开启 = 该模型经 Trae 池的请求以长上下文模式发出；关闭 = 跟随上游。仅对 Trae 池生效，勾选即保存"
                    >
                      长上下文
                    </th>
                    <th className="pb-2 pr-3 text-center font-medium">图片</th>
                    <th className="pb-2 text-right font-medium">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {models.map((m) => {
                    const traeSource = m.sources.find((s) => s.pool === 'trae');
                    const traeDisabled = traeSource?.disabled === true;
                    const traeEfforts = traeSource?.efforts ?? [];
                    const ctxId = m.id.trim().toLowerCase();
                    const ctxOn = longCtx?.has(ctxId) === true;
                    return (
                    <tr
                      key={m.id}
                      className="border-b border-slate-100 last:border-0 dark:border-zinc-800"
                    >
                      <td className="py-2 pr-3 font-mono text-xs font-medium text-slate-700 dark:text-zinc-200">
                        {m.id}
                        {traeDisabled && (
                          <sup
                            className="ml-0.5 font-sans text-[9px] font-bold leading-none text-slate-400 dark:text-zinc-500"
                            title="L1 已禁用：请求不再路由 Trae 源（可在编辑弹框重新启用）"
                          >
                            已禁
                          </sup>
                        )}
                        {m.max_mode && (
                          <sup
                            className="ml-0.5 font-sans text-[9px] font-bold leading-none text-amber-500 dark:text-amber-400"
                            title="支持 Max Mode（1M 上下文）——默认请求不启用：需模型 ID 加 -max 后缀，或勾选「长上下文」"
                          >
                            Max
                          </sup>
                        )}
                      </td>
                      <td className="py-2 pr-3 text-slate-600 dark:text-zinc-300">
                        {m.display || '—'}
                        {m.manual && (
                          <span
                            className="ml-0.5 font-bold text-amber-500"
                            title="已人工维护（L1 覆盖层）"
                          >
                            *
                          </span>
                        )}
                      </td>
                      {/* §6.2 厂商列：条目标注优先（如 Step 5 Preview → 阶跃星辰），未命中显示 — */}
                      <td className="py-2 pr-3 text-xs text-slate-500 dark:text-zinc-400">
                        {m.vendor || '—'}
                      </td>
                      <td className="py-2 pr-3 text-right tabular-nums text-amber-600 dark:text-amber-400">
                        {m.rate != null ? m.rate.toFixed(2) : '—'}
                      </td>
                      <td className="py-2 pr-3 text-xs text-slate-500 dark:text-zinc-400">
                        {traeEfforts.length > 0 ? traeEfforts.join(' / ') : '—'}
                      </td>
                      <td className="py-2 pr-3 text-right tabular-nums text-xs text-slate-500 dark:text-zinc-400">
                        {m.context_length != null ? `${Math.round(m.context_length / 1000)}k` : '—'}
                      </td>
                      <td className="py-2 pr-3 text-center text-xs">
                        {m.max_mode ? (
                          savingLongCtx === ctxId ? (
                            <Spinner />
                          ) : (
                            <input
                              type="checkbox"
                              className="h-3.5 w-3.5 cursor-pointer rounded border-slate-300 text-brand-600 focus:ring-brand-500 disabled:cursor-not-allowed"
                              checked={ctxOn}
                              disabled={longCtx === null || savingLongCtx !== null}
                              title={ctxOn ? '已开启长上下文（取消勾选 = 跟随上游）' : '跟随上游（勾选开启长上下文）'}
                              onChange={(e) => void toggleLongCtx(m.id, e.target.checked)}
                            />
                          )
                        ) : (
                          <span
                            className="text-slate-300 dark:text-zinc-600"
                            title="该模型不支持长上下文，始终跟随上游"
                          >
                            —
                          </span>
                        )}
                      </td>
                      <td className="py-2 pr-3 text-center text-xs">
                        {m.supports_image === true ? (
                          <span className="font-semibold text-emerald-600 dark:text-emerald-400">✓</span>
                        ) : m.supports_image === false ? (
                          <span className="text-slate-400 dark:text-zinc-500">✗</span>
                        ) : (
                          <span className="text-slate-300 dark:text-zinc-600">—</span>
                        )}
                      </td>
                      <td className="py-2 text-right">
                        <button
                          className="btn-ghost !p-2"
                          title="复制接入配置（接口地址 / API Key / 模型 ID）"
                          onClick={() => void copyModelConfig(m.id)}
                        >
                          <Copy size={14} />
                        </button>
                        <button
                          className="btn-ghost inline-flex items-center gap-1 text-xs"
                          onClick={() => void openEdit(m)}
                        >
                          <Pencil size={12} />
                          编辑
                        </button>
                      </td>
                    </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </div>

      {/* 模型元数据编辑弹框（L1 覆盖层，§6.1）：字段全部可留空 = 交由下层自动来源兜底 */}
      <Modal
        open={editing !== null}
        onClose={() => {
          // 确认弹框叠开时 Esc 仅关确认层，避免 keydown 按挂载序把编辑弹框一并关闭
          //（参照 ApiManagerModal subOpenRef 模式）；保存/清除进行中屏蔽 Esc/背景/X 关闭，
          // 与「取消」按钮禁用保持一致，防止操作中弹框被关闭
          if (metaClearConfirm || savingMeta || clearingMeta) return;
          setEditing(null);
        }}
        title={`编辑模型元数据 · ${editing?.id ?? ''}`}
        footer={
          <>
            {editing?.manual && (
              <button
                className="btn-outline mr-auto flex items-center gap-1"
                onClick={() => setMetaClearConfirm(true)}
                disabled={clearingMeta || savingMeta || loadingMeta}
                title="清除 L1 人工覆盖，恢复自动来源链（官网同步 > 内置参考 > 名称推断）"
              >
                <Eraser size={14} />
                {clearingMeta ? '清除中…' : '清除人工值'}
              </button>
            )}
            <button
              className="btn-ghost"
              onClick={() => setEditing(null)}
              disabled={savingMeta || clearingMeta}
            >
              取消
            </button>
            <button
              className="btn-primary flex items-center gap-1"
              onClick={() => void saveMeta()}
              disabled={savingMeta || loadingMeta || clearingMeta}
            >
              {savingMeta ? <Spinner className="text-white" /> : <Save size={15} />}
              {savingMeta ? '保存中…' : '保存'}
            </button>
          </>
        }
      >
        <p className="mb-3 text-xs text-slate-400 dark:text-zinc-500">
          人工维护为最高优先级（L1），官网同步不覆盖；<b>留空 = 未设置</b>，交由下层自动来源兜底。
        </p>
        <div className="grid grid-cols-2 gap-3">
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">展示名</label>
            <input
              className={metaInputCls}
              value={fLabel}
              onChange={(e) => setFLabel(e.target.value)}
              placeholder="留空 = 自动来源"
              disabled={loadingMeta}
            />
          </div>
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">积分倍率</label>
            <input
              className={metaInputCls}
              type="number"
              step="0.01"
              min="0"
              value={fRate}
              onChange={(e) => setFRate(e.target.value)}
              placeholder="留空 = 自动来源"
              disabled={loadingMeta}
            />
          </div>
          <div className="col-span-2">
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">
              思考档位（可多选；全不选 = 未设置）
            </label>
            <div className="flex items-center gap-4">
              {EFFORT_OPTIONS.map((e) => (
                <label key={e} className="flex cursor-pointer items-center gap-1.5 text-xs text-slate-600 dark:text-zinc-300">
                  <input
                    type="checkbox"
                    className="h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                    checked={fEfforts.has(e)}
                    disabled={loadingMeta}
                    onChange={() =>
                      setFEfforts((prev) => {
                        const next = new Set(prev);
                        if (next.has(e)) next.delete(e);
                        else next.add(e);
                        return next;
                      })
                    }
                  />
                  {e}
                </label>
              ))}
            </div>
            {(() => {
              const legacyEfforts = Array.from(fEfforts).filter(
                (e) => !(EFFORT_OPTIONS as readonly string[]).includes(e),
              );
              return legacyEfforts.length > 0 ? (
                <p className="mt-1 text-[11px] leading-4 text-amber-600 dark:text-amber-400">
                  已忽略非 Trae 档位（{legacyEfforts.join(' / ')}），保存后将清除
                </p>
              ) : null;
            })()}
          </div>
          <div>
            <label
              className="mb-1 block text-xs text-slate-500 dark:text-zinc-400"
              title="目录声明：只影响展示，不改变实际请求。需要更长的上下文请用目录表的「长上下文」开关"
            >
              上下文长度（目录声明）
            </label>
            <input
              className={metaInputCls}
              type="number"
              step="1"
              min="0"
              value={fContext}
              onChange={(e) => setFContext(e.target.value)}
              placeholder="如 1000000"
              disabled={loadingMeta}
            />
            <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
              只影响展示，不改变实际请求；需要更长的上下文请勾选目录表的「长上下文」
            </p>
          </div>
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">max_tokens</label>
            <input
              className={metaInputCls}
              type="number"
              step="1"
              min="0"
              value={fMaxTokens}
              onChange={(e) => setFMaxTokens(e.target.value)}
              placeholder="如 96000"
              disabled={loadingMeta}
            />
          </div>
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">图片支持</label>
            <select
              className={metaInputCls}
              value={fImage}
              onChange={(e) => setFImage(e.target.value as '' | 'true' | 'false')}
              disabled={loadingMeta}
            >
              <option value="">未设置（自动来源）</option>
              <option value="true">支持</option>
              <option value="false">不支持</option>
            </select>
          </div>
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">模型启用</label>
            <select
              className={metaInputCls}
              value={fEnabled}
              onChange={(e) => setFEnabled(e.target.value as '' | 'true' | 'false')}
              disabled={loadingMeta}
            >
              <option value="">未设置（默认启用）</option>
              <option value="true">启用</option>
              <option value="false">禁用（不路由 Trae 源）</option>
            </select>
          </div>
        </div>
      </Modal>

      {/* 清除冷却确认弹框（重置类操作，禁 window.confirm） */}
      <Modal
        open={cooldownConfirm}
        onClose={() => setCooldownConfirm(false)}
        title="清除全部账号冷却"
        footer={
          <>
            <button className="btn-outline" onClick={() => setCooldownConfirm(false)}>
              取消
            </button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              onClick={() => {
                setCooldownConfirm(false);
                void clearAllCooldowns();
              }}
              disabled={clearingCooldowns}
            >
              {clearingCooldowns ? '清除中…' : '确认清除'}
            </button>
          </>
        }
      >
        <div className="text-sm">
          确认清除所有账号的冷却状态？
          <div className="mt-1 text-xs text-slate-400">
            清除后冷却中的账号将立即重新参与调度（若故障未恢复可能再次失败冷却）。
          </div>
        </div>
      </Modal>

      {/* 清除模型人工元数据确认弹框（删除 L1 覆盖不可撤销） */}
      <Modal
        open={metaClearConfirm}
        onClose={() => setMetaClearConfirm(false)}
        title={`清除人工元数据 · ${editing?.id ?? ''}`}
        footer={
          <>
            <button className="btn-outline" onClick={() => setMetaClearConfirm(false)}>
              取消
            </button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              onClick={() => {
                setMetaClearConfirm(false);
                void clearMeta();
              }}
              disabled={clearingMeta}
            >
              {clearingMeta ? '清除中…' : '确认清除'}
            </button>
          </>
        }
      >
        <div className="text-sm">
          确认清除模型「{editing?.id}」的 L1 人工覆盖？
          <div className="mt-1 text-xs text-slate-400">
            清除后恢复自动来源链（官网同步 &gt; 内置参考 &gt; 名称推断），人工值不可恢复。
          </div>
        </div>
      </Modal>
    </div>
  );
}
