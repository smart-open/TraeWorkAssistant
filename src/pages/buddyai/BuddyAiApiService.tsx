import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, Globe, Activity, Save, Gauge, Check, X } from 'lucide-react';
import { Badge, Spinner, StatCard } from '../../components/ui';
import PageHeader from '../../components/PageHeader';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { withMinDelay } from '../../lib/delay';
import type { ApiPoolFile, BuddyAiAccountView, GroupView, TagView, WbModelInfo } from '../../types';

/**
 * BuddyAI · 资源调度页（布局对齐国内 Buddy「资源调度」）。
 *
 * 琥珀积分体系说明横幅（含 buddy-ai 池可用积分总余额；未启用国际档时附一键开启）+
 * 池指标三卡（健康账号/池内账号/可用总积分）+ 主体左右分栏（lg:grid-cols-12 各占 6）：
 * 左 = 账号池与调度参数合并面板（账号池选择：已选计数 + 全选/清空 + 右上统一「保存」；
 * 其下资源开关与调度参数节），右 = 同步官网模型卡（同步按钮 + 每日定时同步行 +
 * 模型目录表格）。API 网关启停收敛在顶栏（与其他应用同构）。
 */
/** 模型名系列推断厂商（统一目录无记录时的兜底，对齐国内「按模型名系列推断」口径；
 *  用户实测：gemini-* 恒为 Google、gpt/chatgpt 恒为 ChatGPT、deepseek-* 恒为 DeepSeek） */
function inferVendor(id: string): string | null {
  const s = id.toLowerCase();
  if (s.startsWith('gemini')) return 'Google';
  if (s.startsWith('gpt') || s.startsWith('chatgpt') || /^(o[134](-|$))/.test(s)) return 'ChatGPT';
  if (s.startsWith('deepseek')) return 'DeepSeek';
  if (s.startsWith('claude')) return 'Anthropic';
  if (s.startsWith('qwen')) return '阿里云';
  if (s.startsWith('glm')) return '智谱';
  if (s.startsWith('grok')) return 'xAI';
  if (s.startsWith('mistral') || s.startsWith('magistral') || s.startsWith('codestral')) return 'Mistral';
  if (s.startsWith('kimi') || s.startsWith('moonshot')) return '月之暗面';
  if (s.startsWith('doubao') || s.startsWith('seed')) return '字节跳动';
  if (s.startsWith('llama')) return 'Meta';
  if (s.startsWith('ernie')) return '百度';
  if (s.startsWith('hunyuan')) return '腾讯';
  if (s.startsWith('minimax') || s.startsWith('abab')) return 'MiniMax';
  return null;
}

export default function BuddyAiApiService() {
  const pushToast = useAppStore((s) => s.pushToast);
  const [pool, setPool] = useState<ApiPoolFile | null>(null);
  const [accounts, setAccounts] = useState<BuddyAiAccountView[]>([]);
  const [catalog, setCatalog] = useState<WbModelInfo[]>([]);
  const [catalogSyncing, setCatalogSyncing] = useState(false);
  // 厂商列数据源（对齐国内 §6.2）：WbModelInfo 无 vendor 字段，经统一目录
  // 聚合按模型 id 关联；id 缺失/失败 → 显示 —，不影响主列表
  const [vendorMap, setVendorMap] = useState<Map<string, string>>(new Map());
  // 分组/标签筛选（对齐国内：持久化取号范围，空 = 不限；组 ∩ 标签 D5 交集）
  const [groups, setGroups] = useState<GroupView[]>([]);
  const [tagDefs, setTagDefs] = useState<TagView[]>([]);
  const [poolGroupScope, setPoolGroupScope] = useState<string[]>([]);
  const [poolTagScope, setPoolTagScope] = useState<string[]>([]);
  // 调度参数（per-pool 三参数：并发上限 / 会话粘性 TTL / 对冲阈值，随 onBlur 保存）
  const [aiConcurrency, setAiConcurrency] = useState(1);
  const [aiSessionTtl, setAiSessionTtl] = useState(1800);
  const [aiHedgeMs, setAiHedgeMs] = useState(8000);
  // buddy-ai 池保留积分显式值（issue #91 per-pool 化）：null = 跟随全局 dispatch_policy，
  // 随调度参数 onBlur 保存；全局值仅作回显兜底与文案提示
  const [aiReserveCredits, setAiReserveCredits] = useState<number | null>(null);
  const [reserveCreditsGlobal, setReserveCreditsGlobal] = useState<number | null>(null);
  // 加载自后端的显式值快照（审查 N3 修复）：pool_set 的 None = 保留原值语义下，
  // onBlur 保存链对 null（清空/跟随全局）不传键 = DB 旧显式值清不掉——保存时
  // 判定「编辑态 null + DB 显式值在位」→ 追加 poolReserveReset 真清除
  const loadedAiReserveRef = useRef<number | null>(null);
  // reserve reset 代序（复审 H-1/L-1）：onBlur 清空路径与按钮路径都会发
  // poolReserveReset，两者在途重叠时后发者接管清除意图——过期响应（序号不符）
  // 不得恢复旧值或覆盖编辑态
  const resetSeqRef = useRef(0);
  const [flags, setFlags] = useState<{
    buddyAiEnabled: boolean;
    buddyAiStickyEnabled: boolean;
    buddyAiPoolStickyTtlSecs?: number;
  }>({ buddyAiEnabled: false, buddyAiStickyEnabled: false });
  // flags 实时镜像（docker 批审查修复，并发回退）：onBlur 保存链此前用渲染期闭包
  // flags 快照构造 payload——reset 在途（网络往返）期间用户并发改过其他调度参数时，
  // 补发的 saveFlags 会用陈旧 flags 整包提交，把并发已落库的字段整包回退。
  // 每次渲染同步 ref，补发/保存 payload 一律从 flagsRef.current 构造
  const flagsRef = useRef(flags);
  flagsRef.current = flags;
  const [poolTtl, setPoolTtl] = useState(0);
  // 每日定时同步目录（存 app Settings，即改即存）
  const [catalogTask, setCatalogTask] = useState({ enabled: true, hhmm: '05:55' });
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [poolSaving, setPoolSaving] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  // 账号池本地编辑态（desired enabled；保存时统一提交 diff，对齐国内「右上角保存」模式）
  const [pendingEnabled, setPendingEnabled] = useState<Record<string, boolean>>({});
  // 调度参数最近一次落库值（审查修复 P3 同源：onBlur 未改动不重复保存——原实现每次
  // 失焦都触发 poolSet + 「已保存」toast，用户仅点击路过输入框也会弹保存噪音）
  const savedParamsRef = useRef<Record<string, number>>({});
  // 伪流式（issue #213）：状态持久化保存（api_pool），重启保留；
  // null = 读取失败（开关置灰按默认关展示），点「刷新」可恢复；
  // 分组/标签 chip 乐观回滚序号门控（macos_main 审查修复：慢败旧操作的失败回滚不得
  // 覆盖其后已成功落库并回读的新状态——每次乐观 set 递增序号，回滚仅当序号未变时执行）
  const scopeSeqRef = useRef(0);
  const [pseudoEnabled, setPseudoEnabled] = useState<boolean | null>(null);
  // 池级换号重试预算（0 = 旧行为：重试机会 = 池内账号数）
  const [pseudoBudget, setPseudoBudget] = useState<number | null>(null);
  // 伪流式等待期 keep-alive 间隔秒数（全局配置，两档共用；0 = 关闭，0–60）
  const [pseudoKeepalive, setPseudoKeepalive] = useState<number | null>(null);
  // 伪流式首字降级阈值秒（issue #213 P3-3，全局配置两档共用；0 = 关闭降级，0–60）
  const [pseudoTtft, setPseudoTtft] = useState<number | null>(null);
  // 伪流式数值参数最近落库值（审查修复：onBlur 与「最近落库值」比较而非 state——
  // 清空输入（Number("")=0）或改后回退原值时 state 已等于 clamped，按 state 判断会
  // 漏保存导致前后端分叉；保存成功才记入 ref，与 savedParamsRef 同范式）
  const savedPseudoRef = useRef<{ budget: number | null; keepalive: number | null; ttft: number | null }>({
    budget: null,
    keepalive: null,
    ttft: null,
  });
  // 伪流式回读序号门控（macos_main 合并审查 Medium：savePseudoParam 失败路径的
  // loadPseudo 迟到回读会覆盖其后 togglePseudo 已乐观成功的新状态与 savedPseudoRef
  // ——回读入口递增序号，写回仅当序号未变时执行，与 scopeSeqRef 同法）
  const pseudoSeqRef = useRef(0);
  // 保存请求序号守卫（审查 #6，与 ResourceSummary F2 同类竞态）：连续保存时旧请求
  // 慢败返回，陈旧快照回滚会覆盖其后已成功保存的字段并可能经下次 onBlur 写回后端
  const saveSeqRef = useRef(0);
  // reserve 保存序号守卫（docker 批审查修复）：poolReserveReset/poolSet 乱序时旧
  // 响应不得写基线 ref 或恢复 prevRef（与 saveSeqRef 同范式，独立计数防串扰）
  const reserveSaveSeqRef = useRef(0);
  // flags 慢败回滚序号门控（macos_main 审查修复 #6，保留）：refresh() 外部回读会
  // 整体覆盖 flags——回读入口与 saveFlags 乐观 set 均递增，本保存慢败回滚仅当序号
  // 未变（无外部回读接管、无并发新保存）时执行；与下方函数式回滚叠加：即便回滚
  // 被放行，也只回滚本次 patch 键，不整份覆盖
  const flagsSeqRef = useRef(0);
  // reset 按钮 in-flight 状态（docker 批审查修复）：并发禁用按钮，防与保存链交错
  const [reserveSaving, setReserveSaving] = useState(false);
  // refresh 序号守卫（2026-11-20 审查修复，Medium）：savePool 结束后的 refresh() 与
  // 用户点「刷新」或挂载 effect 并发时，两个 Promise.all 乱序 resolve，旧快照
  // （含旧 pool、旧 pendingEnabled 清空）覆盖新快照——保存后列表回跳旧 disabled 态
  const refreshSeqRef = useRef(0);

  const refreshCatalog = useCallback(async () => {
    const [cat, unified] = await Promise.all([
      api.apiServer.buddyAiCatalogList().catch(() => [] as WbModelInfo[]),
      api.apiServer.unifiedModels().catch(() => []),
    ]);
    setCatalog(cat);
    // 新增模型需重取统一目录关联 vendor（否则新行厂商列恒 —）
    setVendorMap(new Map(unified.filter((m) => m.vendor).map((m) => [m.id, m.vendor])));
  }, []);

  const refresh = useCallback(async () => {
    const seq = ++refreshSeqRef.current;
    setLoading(true);
    try {
      const [pf, accs, cat, unified, gs, tags] = await Promise.all([
        api.apiServer.poolList().catch((e) => {
          // FM-1 审查修复：池配置加载失败必须可见（原静默吞掉 → 横幅显示「未启用」
          // 假态，点一键开启又报池未加载，用户无从分辨）
          pushToast('error', `池配置加载失败：${String(e).slice(0, 120)}`);
          return null;
        }),
        api.buddyai.accountsList().catch((e) => {
          pushToast('error', `账号列表加载失败：${String(e).slice(0, 120)}`);
          return [] as BuddyAiAccountView[];
        }),
        api.apiServer.buddyAiCatalogList().catch(() => [] as WbModelInfo[]),
        api.apiServer.unifiedModels().catch(() => []),
        api.groups.sharedList().catch(() => [] as GroupView[]),
        api.tags.list().catch(() => [] as TagView[]),
      ]);
      // 过期响应丢弃（序号守卫）：新请求已发出，旧快照不得覆盖新数据
      if (seq !== refreshSeqRef.current) return;
      setPool(pf);
      setAccounts(accs);
      setCatalog(cat);
      setVendorMap(new Map(unified.filter((m) => m.vendor).map((m) => [m.id, m.vendor])));
      setGroups(gs);
      setTagDefs(tags);
      setPendingEnabled({});
      if (pf) {
        // 外部回读将整体覆盖 flags：递增序号使任何在途保存的慢败回滚失效（#6）
        flagsSeqRef.current++;
        setFlags({
          buddyAiEnabled: pf.buddy_ai_enabled ?? false,
          buddyAiStickyEnabled: pf.buddy_ai_sticky_enabled ?? false,
        });
        setPoolTtl(pf.buddy_ai_pool_sticky_ttl_secs ?? 0);
        setPoolGroupScope(pf.buddy_ai_group_ids ?? []);
        setPoolTagScope(pf.buddy_ai_tag_ids ?? []);
        setAiConcurrency(pf.buddy_ai_account_concurrency_limit ?? 1);
        setAiSessionTtl(pf.buddy_ai_sticky_ttl_secs ?? 1800);
        setAiHedgeMs(pf.buddy_ai_hedge_threshold_ms ?? 8000);
        // buddy-ai 池保留积分回显（issue #91 per-pool 化）：null = 跟随全局
        setAiReserveCredits(pf.buddy_ai_reserve_credits ?? null);
        loadedAiReserveRef.current = pf.buddy_ai_reserve_credits ?? null;
        // onBlur 去重基线：显式值落库值即基线；null（跟随全局）时 onBlur 由
        // 「未编辑不保存」守卫拦截，基线取 NaN 永不匹配（对齐本页 savedParamsRef 范式）
        savedParamsRef.current = {
          concurrency: pf.buddy_ai_account_concurrency_limit ?? 1,
          poolTtl: pf.buddy_ai_pool_sticky_ttl_secs ?? 0,
          sessionTtl: pf.buddy_ai_sticky_ttl_secs ?? 1800,
          hedge: pf.buddy_ai_hedge_threshold_ms ?? 8000,
          reserve: pf.buddy_ai_reserve_credits ?? Number.NaN,
        };
      }
      // 全局默认保留积分（issue #91 per-pool 化）：仅作回显兜底与文案提示
      api.apiServer
        .dispatchPolicyGet()
        .then((p) => setReserveCreditsGlobal(p.reserve_credits))
        .catch(() => {});
    } finally {
      // 仅当前序号才收 loading（过期请求早退时不抢最新请求的进行中态）
      if (seq === refreshSeqRef.current) setLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void refresh();
    api.misc
      .settingsGet()
      .then((st) => {
        setCatalogTask({
          enabled: st.buddy_ai_catalog_sync_enabled ?? true,
          hhmm: st.buddy_ai_catalog_sync_hhmm || '05:55',
        });
      })
      .catch(() => {
        // 审查修复（2026-11-20，Medium）：静默吞错时 UI 停留默认值假态，用户随手
        // 碰开关就会把默认值写回后端——加载失败必须可见
        pushToast('error', '每日定时同步配置加载失败，请点「刷新」重试后再修改');
      });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refresh]);

  // 伪流式回显（issue #213）：失败置 null（开关置灰按默认关展示），点「刷新」可恢复
  const loadPseudo = useCallback(async () => {
    // 序号门控（macos_main 合并审查 Medium）：入口递增，写回仅当序号未变——
    // 迟到的旧回读不得覆盖其后已乐观成功的开关/参数状态
    const seq = ++pseudoSeqRef.current;
    try {
      const [sw, budgets, ka, ttft] = await Promise.all([
        api.apiServer.pseudoStreamSwitchesGet(),
        api.apiServer.retryBudgetsGet(),
        api.apiServer.pseudoKeepaliveGet(),
        api.apiServer.pseudoTtftFallbackGet(),
      ]);
      if (seq !== pseudoSeqRef.current) return;
      setPseudoEnabled(sw.buddy_ai);
      setPseudoBudget(budgets.buddy_ai);
      setPseudoKeepalive(ka);
      setPseudoTtft(ttft);
      savedPseudoRef.current = { budget: budgets.buddy_ai, keepalive: ka, ttft };
    } catch {
      if (seq !== pseudoSeqRef.current) return;
      setPseudoEnabled(null);
      setPseudoBudget(null);
      setPseudoKeepalive(null);
      setPseudoTtft(null);
      savedPseudoRef.current = { budget: null, keepalive: null, ttft: null };
    }
  }, []);

  useEffect(() => {
    void loadPseudo();
  }, [loadPseudo]);

  /** 伪流式开关切换（issue #213）：乐观更新 + 失败回滚，即时生效且持久化（重启保留） */
  const togglePseudo = async (enabled: boolean) => {
    // 作废在途回读（审查修复）：切换期间到达的旧 loadPseudo 回读不得覆盖
    // 新态与 savedPseudoRef（Buddy 页同构）
    pseudoSeqRef.current += 1;
    const prev = pseudoEnabled;
    setPseudoEnabled(enabled);
    try {
      await api.apiServer.pseudoStreamSwitchSet('buddy_ai', enabled);
      pushToast(
        'success',
        `已${enabled ? '开启' : '关闭'}buddy-ai 池伪流式（即时生效，重启保留）`,
      );
    } catch (err) {
      // 条件回滚（审查修复：快速连点+失败时陈旧 prev 会覆盖新状态——仅当 state
      // 仍等于本次乐观值才回滚，其后已成功的切换不被乱序旧失败覆盖）
      setPseudoEnabled((cur) => (cur === enabled ? prev : cur));
      pushToast('error', `切换伪流式开关失败：${String(err)}`);
    }
  };

  /** 伪流式数值参数（重试预算 / keep-alive 秒 / 首字降级秒）保存：后端 clamp 归一，即时生效且持久化 */
  const savePseudoParam = async (kind: 'budget' | 'keepalive' | 'ttft', value: number) => {
    // 作废在途回读（审查修复）：保存成功后的旧回读不得覆盖新值
    pseudoSeqRef.current += 1;
    try {
      if (kind === 'budget') {
        await api.apiServer.retryBudgetSet('buddy_ai', value);
        savedPseudoRef.current.budget = value;
        pushToast('success', `已保存 buddy-ai 池重试预算（${value}，即时生效，重启保留）`);
      } else if (kind === 'keepalive') {
        await api.apiServer.pseudoKeepaliveSet(value);
        savedPseudoRef.current.keepalive = value;
        pushToast('success', `已保存伪流式 keep-alive 间隔（${value} 秒，即时生效，重启保留）`);
      } else {
        await api.apiServer.pseudoTtftFallbackSet(value);
        savedPseudoRef.current.ttft = value;
        pushToast('success', `已保存伪流式首字降级阈值（${value} 秒，即时生效，重启保留）`);
      }
    } catch (err) {
      pushToast('error', `保存失败：${String(err)}`);
      void loadPseudo();
    }
  };

  const saveFlags = async (next: {
    buddyAiEnabled: boolean;
    buddyAiStickyEnabled: boolean;
    buddyAiPoolStickyTtlSecs?: number;
    buddyAiAccountConcurrencyLimit?: number;
    buddyAiStickyTtlSecs?: number;
    buddyAiHedgeThresholdMs?: number;
    buddyAiGroupIds?: string[];
    buddyAiTagIds?: string[];
    /** buddy-ai 池保留积分显式值（issue #91 per-pool 化，0 = 关闭本池过滤）。
     * 注意：本键仅存在于 next 入参（payload 源），不属于 flags state 声明形状——
     * 保留积分编辑态独立维护在 aiReserveCredits state（见 onBlur 保存点） */
    buddyAiReserveCredits?: number;
  }) => {
    if (!pool) {
      pushToast('error', '池配置未加载，无法保存（请先刷新重试）');
      return false;
    }
    // 游离键剥离（docker 批审查修复，H2）：构造 payload 前解构剥离
    // buddyAiReserveCredits——原乐观更新 setFlags(next) 把该键混进 flags state，
    // 此后任意开关/TTL 保存经 {...flags, ...} 展开都会把残留的旧 reserve 值随
    // payload 静默写回 DB（「恢复跟随全局」后再切任一开关即复现）。
    // reserve 仅由 onBlur 保存点显式携带进 payload
    const { buddyAiReserveCredits: _reserveOverride, ...flagsPatch } = next;
    // 序号守卫（F2 同范式）：仅最新一次请求允许回滚/saving 复位，乱序旧失败不得
    // 用陈旧快照覆盖其后已成功保存的字段
    const seq = ++saveSeqRef.current;
    setSaving(true);
    // 乐观更新（审查 P2：原在 await 之后 setFlags，保存进行中（≥400ms）再点
    // 另一个开关会基于旧 flags 快照提交，把第一次改动静默回退）。已知取舍：
    // flagsPatch 仅剥离 reserve 游离键，分组/标签/并发等游离键仍会随 patch 混入
    // flags state（与旧版一致，无实害——回滚循环会一并还原；reserve 是唯一
    // 「pool_set None=保留原值」双语义键，混入会真实破坏保存链，故只剥离它）。
    // M10b：分组/标签 chip 是独立 state，失败回滚需各自的调用时快照；入口记录
    // scopeSeqRef 当前序号，chip 慢败回滚仅当代序未变时执行
    const prev = flagsRef.current;
    const prevGroups = poolGroupScope;
    const prevTags = poolTagScope;
    const seqAtCall = scopeSeqRef.current;
    // flags 独立单调序号（#6）：saveFlags 自身做乐观 setFlags 故入口递增，
    // 其后的并发保存或 refresh() 回读都会使本次慢败回滚失效
    const flagsSeqAtCall = ++flagsSeqRef.current;
    setFlags(flagsPatch);
    try {
      await withMinDelay(
        api.apiServer.poolSet(pool.enabled_uids, pool.strategy, pool.group_ids, next),
        400,
      );
      pushToast(
        'success',
        next.buddyAiEnabled ? 'buddy-ai 国际档已开启（独立池参与调度）' : '已保存 buddy-ai 调度配置',
      );
      // 保存后回读池快照（第4轮审查 H-1，对齐其余四页）：payload 无条件整包回传
      // 加载时的 enabled_uids/strategy/group_ids，页面停留期间他端（全局 API 管理
      // 弹窗等）改动 Trae 池白名单/策略/分组时，旧快照回传会静默回退且无自愈——
      // 成功后立即同步最新快照收窄窗口。仅保鲜 pool state（flags/ref/编辑态不动，
      // 回读不覆盖用户输入本意）
      // 序号守卫（审查修复①）：回读发起即自增 refreshSeqRef——在途刷新的池快照
      // 发起早于 poolSet 落库，晚于回读 resolve 时不得用旧快照覆盖落库后真值
      // （UI-DB 分叉）；同时接管 loading 收口：被本回读取代的刷新不会再走
      // finally 清 loading，由回读负责收口
      const rseq = ++refreshSeqRef.current;
      try {
        const pf = await api.apiServer.poolList();
        if (rseq === refreshSeqRef.current) {
          setPool(pf);
          setLoading(false);
        }
      } catch {
        if (rseq === refreshSeqRef.current) setLoading(false);
        /* 快照同步失败不阻塞保存结果，下次刷新自愈 */
      }
      return true;
    } catch (err) {
      if (seq === saveSeqRef.current) {
        // 回滚序号门控（#6）：本保存失败时若其后已有新的乐观 set/外部 refresh 回读
        // （序号已变），调用时陈旧快照的回滚会把回读真值抹回旧值，后续保存还会把
        // 回退值写回后端——仅当序号未变时回滚。与下方函数式回滚叠加：即便放行，
        // 也仅回滚本次 patch 键，不整份覆盖并发已成功落库的其他字段
        if (flagsSeqRef.current === flagsSeqAtCall) {
          // 按本次 patch 字段函数式回滚（审查修复）：不用陈旧快照整份覆盖，基于最新
          // state 仅回滚本次 patch 键，避免连带抹掉并发已成功落库的其他字段
          setFlags((cur) => {
            const revert = { ...cur };
            for (const k of Object.keys(flagsPatch) as Array<keyof typeof flagsPatch>) {
              (revert as Record<string, unknown>)[k] = prev[k as keyof typeof prev];
            }
            return revert;
          });
          pushToast('error', `保存失败：${String(err).slice(0, 160)}`);
        }
      } else {
        // 复审 No.2：本次失败已被更新的保存/回读取代，静默不上报（后续保存成功
        // 会自动收敛，弹 toast 反成虚假提示）；仅补诊断日志便于排查
        console.warn('[BuddyAiApiService] 保存请求已被更新的保存取代，失败已静默：', err);
      }
      // M10b 修复：chip 乐观高亮随本次 patch 回滚（原只回滚 flags，chip 保持
      // 高亮但后端未落库，展示与实际状态分叉）；scopeSeqRef 序号门控防止慢败
      // 回滚覆盖其后已成功的乐观 set（审查修复）
      if (next.buddyAiGroupIds !== undefined && scopeSeqRef.current === seqAtCall) setPoolGroupScope(prevGroups);
      if (next.buddyAiTagIds !== undefined && scopeSeqRef.current === seqAtCall) setPoolTagScope(prevTags);
      return false;
    } finally {
      if (seq === saveSeqRef.current) setSaving(false);
    }
  };

  /** 账号池统一保存：对本地编辑态与当前状态的 diff 逐个提交启停 */
  const savePool = async () => {
    const diffs = accounts.filter(
      (a) => pendingEnabled[a.id] !== undefined && pendingEnabled[a.id] === a.disabled,
    );
    if (diffs.length === 0) {
      pushToast('info', '账号池无改动');
      return;
    }
    setPoolSaving(true);
    // 逐项容错（FH-4 同源，对齐账号管理页批量移除）：单项失败不中断其余项，
    // 结束后统一刷新回滚显示 + 失败清单提示（审查残留项修复：原中途失败即中断，
    // 用户无法知道哪些账号已生效）
    const failed: string[] = [];
    for (const a of diffs) {
      try {
        await withMinDelay(api.buddyai.accountToggle(a.id, !pendingEnabled[a.id]), 200);
      } catch (err) {
        failed.push(`${a.nickname || a.id}（${String(err).slice(0, 80)}）`);
      }
    }
    if (failed.length === 0) {
      pushToast(
        'success',
        `账号池已保存（启用 ${diffs.filter((a) => pendingEnabled[a.id]).length} / 停用 ${diffs.filter((a) => !pendingEnabled[a.id]).length}）`,
      );
    } else {
      pushToast(
        'error',
        `账号池部分保存失败（成功 ${diffs.length - failed.length}/${diffs.length}）：${failed.join('；')}`,
      );
    }
    try {
      await refresh();
    } finally {
      setPoolSaving(false);
    }
  };

  /** 每日定时同步目录：开关/时刻即改即存（与国内「每日定时同步行」同范式） */
  const saveCatalogTask = async (next: { enabled: boolean; hhmm: string }) => {
    const prev = catalogTask;
    setCatalogTask(next);
    try {
      await api.misc.settingsSet({
        buddy_ai_catalog_sync_enabled: next.enabled,
        buddy_ai_catalog_sync_hhmm: next.hhmm || '05:55',
      });
      // 写操作成功可见反馈（M10a，审查 L27）：原只有失败 toast；文案含触发时刻
      pushToast(
        'success',
        next.enabled ? `每日定时同步已保存（每天 ${next.hhmm || '05:55'} 触发）` : '每日定时同步已关闭',
      );
      await useAppStore.getState().refreshSettings().catch(() => {
        /* 全局设置快照刷新失败不阻塞本地保存结果，下次刷新自愈 */
      });
    } catch (err) {
      // P2-8 审查修复：失败回滚不能无条件覆写——保存请求飞行中用户可能已再次
      // 改动开关（乐观 UI 二次编辑），prev 快照整体回滚会把用户的新输入一并
      // 吞掉。仅当 catalogTask 仍是本次请求写入的 next（无并发编辑）才回滚；
      // 已被用户改动则保留新值，错误提示已足够引导用户重试保存
      setCatalogTask((cur) =>
        cur.enabled === next.enabled && cur.hhmm === next.hhmm ? prev : cur,
      );
      pushToast('error', `保存定时同步配置失败：${String(err).slice(0, 120)}`);
    }
  };

  const refreshAll = async () => {
    setRefreshing(true);
    try {
      await refresh();
      await refreshCatalog();
      // macos_main 合并审查 Low：顶栏刷新一并回读伪流式状态——网关重启会复位
      // 伪流式开关/预算（仅内存热切换），不回读则顶栏刷新后与服务实际状态分叉
      await loadPseudo();
    } finally {
      setRefreshing(false);
    }
  };

  const enabled = (a: BuddyAiAccountView) => pendingEnabled[a.id] ?? !a.disabled;
  const selCount = accounts.filter(enabled).length;
  // 分组/标签取号范围（与后端装配语义一致：组按 group_id、标签按 tag→uids，D5 交集；
  // 均 = 不限）
  const tagUidSets = useMemo(
    () => tagDefs.map((t) => ({ id: t.id, uids: new Set(t.uids ?? []) })),
    [tagDefs],
  );
  const inPoolScope = (a: BuddyAiAccountView) =>
    (poolGroupScope.length === 0 ||
      (a.group_id != null && poolGroupScope.includes(a.group_id))) &&
    (poolTagScope.length === 0 || tagUidSets.some((t) => poolTagScope.includes(t.id) && t.uids.has(a.id)));
  const dispatchable = accounts.filter((a) => !a.disabled && a.has_credential && !a.needs_relogin);
  const totalCredits = accounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0);
  const withCredits = accounts.filter((a) => a.credits_balance != null).length;

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="BuddyAI · 资源调度"
        desc="服务资源池管理 · 上游开关与模型目录 · 资源提供给API网关使用"
        actions={
          <button
            className="btn-outline inline-flex items-center gap-1.5"
            onClick={() => void refreshAll()}
            disabled={loading || refreshing}
          >
            {loading || refreshing ? <Spinner /> : <RefreshCw size={14} />} 刷新
          </button>
        }
      />

      {/* 积分体系说明（对齐国内琥珀横幅：标题+标签+说明行+右余额；未启用国际档时附一键开启） */}
      <div className="rounded-xl border border-amber-300/70 bg-amber-50/80 px-3.5 py-2.5 dark:border-amber-700/40 dark:bg-amber-900/10">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs font-semibold text-amber-800 dark:text-amber-200">积分体系说明</span>
          <span className="rounded bg-amber-200 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:bg-amber-700/50 dark:text-amber-100">
            本服务消耗 buddy-ai 积分
          </span>
          {!flags.buddyAiEnabled && (
            <button
              className="btn-outline ml-auto shrink-0 !px-2 !py-0.5 text-xs"
              disabled={saving}
              onClick={() => void saveFlags({ ...flagsRef.current, buddyAiEnabled: true })}
            >
              一键开启国际档
            </button>
          )}
        </div>
        <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-slate-500 dark:text-zinc-400">
          <span>
            buddy-ai 积分：签到 / 套餐获取，各模型按目录积分倍率消耗（免费模型 x0.00 不扣分）；国际档请求由
            buddy-ai 独立池服务，轮换消耗各账号积分（粘性会话 / 模型级冷却同现有实现）。
          </span>
          <span className="ml-auto">
            含凭证账号积分总余额：
            <span className="font-bold tabular-nums text-amber-700 dark:text-amber-300">
              {withCredits > 0
                ? totalCredits.toLocaleString('zh-CN', { maximumFractionDigits: 2 })
                : '未知'}
            </span>
            <span className="ml-1 opacity-75">（{withCredits}/{accounts.length} 个已取数）</span>
          </span>
        </div>
      </div>

      {/* 池指标三卡（对齐国内 grid-cols-3） */}
      <div className="mt-4 grid grid-cols-3 gap-3">
        <StatCard
          label="健康账号"
          value={dispatchable.length}
          hint="含凭证且无需重新登录，可参与调度"
          tone="green"
        />
        <StatCard
          label="池内账号"
          value={accounts.length}
          hint={`需重登 ${accounts.filter((a) => a.needs_relogin).length} · 未勾选 ${accounts.filter((a) => !enabled(a)).length}`}
          tone="violet"
        />
        <StatCard
          label="可用总积分"
          value={withCredits > 0 ? totalCredits.toFixed(2) : '—'}
          hint="积分同步后展示（积分看板）"
          tone="amber"
        />
      </div>

      {/* 主体左右分栏（对齐国内 grid-cols-12 各占 6） */}
      <div className="mt-4 grid grid-cols-1 items-start gap-4 lg:grid-cols-12">
        {/* 左列：账号池与调度参数合并面板（统一「保存」） */}
        <div className="card lg:col-span-6">
          <div className="border-b border-slate-100 px-4 py-3 dark:border-zinc-800">
            <div className="mb-3 flex items-center justify-between gap-2">
              <div className="flex items-center gap-2">
                <Activity size={16} className="text-brand-500" />
                <span className="text-sm font-medium">账号池选择</span>
                <span className="text-xs text-slate-400">已选 {selCount}/{accounts.length}</span>
              </div>
              <div className="flex items-center gap-1">
                {accounts.length > 0 && (
                  <>
                    <button
                      className="btn-ghost px-2 py-0.5 text-xs"
                      onClick={() => setPendingEnabled(Object.fromEntries(accounts.map((a) => [a.id, true])))}
                    >
                      全选
                    </button>
                    <button
                      className="btn-ghost px-2 py-0.5 text-xs"
                      onClick={() => setPendingEnabled(Object.fromEntries(accounts.map((a) => [a.id, false])))}
                    >
                      清空
                    </button>
                  </>
                )}
                <button className="btn-outline" onClick={() => void savePool()} disabled={poolSaving}>
                  {poolSaving ? <Spinner /> : <Save size={15} />} 保存
                </button>
              </div>
            </div>
            <p className="text-xs text-slate-400">
              {accounts.length === 0
                ? '暂无池内账号'
                : '勾选账号参与 buddy-ai 国际档调度（清空 = 全部退出调度）；改动随右上角「保存」统一生效'}
            </p>
            {/* 分组/标签筛选（对齐国内：持久化取号范围，随保存即时生效；组 ∩ 标签 D5 交集） */}
            {accounts.length > 0 && (
              <>
                <div className="mt-2 flex flex-wrap items-center gap-1.5">
                  <span className="shrink-0 text-[11px] text-slate-400">分组筛选</span>
                  {groups.map((g) => {
                    const active = poolGroupScope.includes(g.id);
                    return (
                      <button
                        key={g.id}
                        className={`rounded-full border px-2 py-0.5 text-[11px] transition ${
                          active
                            ? 'border-brand-400 bg-brand-500/10 font-medium text-brand-600 dark:text-brand-400'
                            : 'border-slate-200 text-slate-500 hover:bg-slate-50 dark:border-zinc-700 dark:text-zinc-400 dark:hover:bg-zinc-800'
                        }`}
                        onClick={() => {
                          const next = active
                            ? poolGroupScope.filter((x) => x !== g.id)
                            : [...poolGroupScope, g.id];
                          // 审查修复（L28）：调用前捕获快照，保存失败按 patch 回滚乐观高亮；
                          // 序号门控防止慢败回滚覆盖其后已成功的乐观 set
                          const prev = poolGroupScope;
                          const mySeq = ++scopeSeqRef.current;
                          setPoolGroupScope(next);
                          void saveFlags({ ...flagsRef.current, buddyAiGroupIds: next }).then((ok) => {
                            if (!ok && scopeSeqRef.current === mySeq) setPoolGroupScope(prev);
                          });
                        }}
                      >
                        {g.name}
                      </button>
                    );
                  })}
                  {poolGroupScope.length > 0 && (
                    <button
                      className="btn-ghost px-1.5 py-0.5 text-[11px] text-slate-400"
                      onClick={() => {
                        // 审查修复（L28）：调用前捕获快照，保存失败按 patch 回滚乐观高亮；
                        // 序号门控防止慢败回滚覆盖其后已成功的乐观 set
                        const prev = poolGroupScope;
                        const mySeq = ++scopeSeqRef.current;
                        setPoolGroupScope([]);
                        void saveFlags({ ...flagsRef.current, buddyAiGroupIds: [] }).then((ok) => {
                          if (!ok && scopeSeqRef.current === mySeq) setPoolGroupScope(prev);
                        });
                      }}
                    >
                      清空
                    </button>
                  )}
                </div>
                <p className="mt-1 text-[11px] text-slate-400">
                  分组筛选作用于 buddy-ai 池取号范围，保存后即时生效；不选分组 = 全部参与（分组在「账号管理 → 分组管理」维护）。
                </p>
                {(tagDefs.length > 0 || poolTagScope.length > 0) && (
                  <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
                    <span className="shrink-0 text-[11px] text-slate-400">标签筛选</span>
                    {tagDefs.map((t) => {
                      const active = poolTagScope.includes(t.id);
                      return (
                        <button
                          key={t.id}
                          className={`rounded-full border px-2 py-0.5 text-[11px] transition ${
                            active
                              ? 'border-sky-400 bg-sky-500/10 font-medium text-sky-600 dark:text-sky-400'
                              : 'border-slate-200 text-slate-500 hover:bg-slate-50 dark:border-zinc-700 dark:text-zinc-400 dark:hover:bg-zinc-800'
                          }`}
                          onClick={() => {
                            const next = active
                              ? poolTagScope.filter((x) => x !== t.id)
                              : [...poolTagScope, t.id];
                            // 审查修复（L28）：调用前捕获快照，保存失败按 patch 回滚乐观高亮；
                            // 序号门控防止慢败回滚覆盖其后已成功的乐观 set
                            const prev = poolTagScope;
                            const mySeq = ++scopeSeqRef.current;
                            setPoolTagScope(next);
                            void saveFlags({ ...flagsRef.current, buddyAiTagIds: next }).then((ok) => {
                              if (!ok && scopeSeqRef.current === mySeq) setPoolTagScope(prev);
                            });
                          }}
                        >
                          {t.name}
                        </button>
                      );
                    })}
                    {poolTagScope.length > 0 && (
                      <button
                        className="btn-ghost px-1.5 py-0.5 text-[11px] text-slate-400"
                        onClick={() => {
                          // 审查修复（L28）：调用前捕获快照，保存失败按 patch 回滚乐观高亮；
                          // 序号门控防止慢败回滚覆盖其后已成功的乐观 set
                          const prev = poolTagScope;
                          const mySeq = ++scopeSeqRef.current;
                          setPoolTagScope([]);
                          void saveFlags({ ...flagsRef.current, buddyAiTagIds: [] }).then((ok) => {
                            if (!ok && scopeSeqRef.current === mySeq) setPoolTagScope(prev);
                          });
                        }}
                      >
                        清空
                      </button>
                    )}
                  </div>
                )}
              </>
            )}
          </div>

          {/* 账号池选择（勾选行 + 健康徽标 + 积分，对齐国内；不再显示启用/停用徽标） */}
          <div className="max-h-72 overflow-y-auto">
            {loading ? (
              <p className="py-8 text-center text-xs text-slate-400">加载中…</p>
            ) : accounts.length === 0 ? (
              <p className="py-8 text-center text-xs text-slate-400">暂无账号，先到「账号管理」导入。</p>
            ) : (
              accounts.map((a) => {
                // 分组/标签范围外账号半透明标记（对齐国内「筛选外」；勾选仍可保存，
                // 但只有范围内的账号实际入池——与后端装配语义一致）
                const filteredOut = !inPoolScope(a);
                return (
                <div
                  key={a.id}
                  className={`flex items-center justify-between gap-3 border-b border-slate-50 px-4 py-2.5 last:border-0 dark:border-zinc-800/50 ${
                    filteredOut ? 'opacity-50' : ''
                  }`}
                >
                  <label className="flex min-w-0 flex-1 cursor-pointer items-center gap-2">
                    <input
                      type="checkbox"
                      className="mt-0"
                      checked={enabled(a)}
                      onChange={(e) => setPendingEnabled((p) => ({ ...p, [a.id]: e.target.checked }))}
                    />
                    <span className="min-w-0 flex-1">
                      {/* 名称 + 徽标同行（对齐国内 Buddy 账号池选择列表：在线/就绪等徽标紧跟账号名） */}
                      <span className="flex min-w-0 items-center gap-1.5">
                        <span className="truncate text-sm font-medium">{a.nickname || a.id}</span>
                        {(a.is_current_workbuddy || a.is_current_codebuddy) && (
                          <Badge tone="green">在线</Badge>
                        )}
                        {filteredOut && <Badge tone="slate">筛选外</Badge>}
                        {a.needs_relogin ? (
                          <Badge tone="amber">需重登</Badge>
                        ) : !a.has_credential ? (
                          <Badge tone="red">无凭证</Badge>
                        ) : (
                          <Badge tone="green">就绪</Badge>
                        )}
                      </span>
                      <span className="block truncate text-[11px] text-slate-400">{a.uid || a.id}</span>
                    </span>
                  </label>
                  {/* 积分右侧独立列（两位小数 tabular-nums，对齐国内「2415.24 积分」展示） */}
                  <span className="shrink-0 text-right tabular-nums text-xs text-slate-500">
                    {a.credits_balance != null ? `${a.credits_balance.toFixed(2)} 积分` : '余额未知'}
                  </span>
                </div>
                );
              })
            )}
          </div>

          <div className="border-t border-slate-100 px-4 py-3 dark:border-zinc-800">
            {/* 资源开关与调度参数（对齐国内：上游状态徽标 + 开关两行式 + 调度参数右对齐输入） */}
            <div className="mb-2 flex items-center gap-2">
              <Globe size={14} className="text-brand-500" />
              <span className="text-sm font-medium">资源开关与调度参数</span>
              {saving && <span className="text-xs text-slate-400">保存中…</span>}
            </div>
            <div className="mb-2">
              {flags.buddyAiEnabled ? (
                <Badge tone="green">上游已启用</Badge>
              ) : (
                <Badge tone="amber">上游未启用 — buddy-ai 源模型将显式报错</Badge>
              )}
            </div>
            <div className="space-y-1.5">
              <label
                className="flex cursor-pointer items-start gap-2.5 rounded-md px-1.5 py-1.5 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50"
              >
                <input
                  type="checkbox"
                  className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                  checked={flags.buddyAiEnabled}
                  onChange={(e) => void saveFlags({ ...flagsRef.current, buddyAiEnabled: e.target.checked })}
                />
                <span className="min-w-0">
                  <span className="block text-xs text-slate-700 dark:text-zinc-200">启用 buddy-ai 国际档</span>
                  <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    {/* 审查修复（M9 同款）：登录入口实名是「账号管理」页（原「BuddyAI 页」非页面名，用户无法定位） */}
                    开启后「buddy-ai」档参与调度（与国内 Buddy 档平级、独立账号池/粘性/记账）；需先在「账号管理」页登录国际账号
                  </span>
                </span>
              </label>
              <label
                className="flex cursor-pointer items-start gap-2.5 rounded-md px-1.5 py-1.5 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50"
              >
                <input
                  type="checkbox"
                  className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                  checked={flags.buddyAiStickyEnabled}
                  onChange={(e) => void saveFlags({ ...flagsRef.current, buddyAiStickyEnabled: e.target.checked })}
                />
                <span className="min-w-0">
                  <span className="block text-xs text-slate-700 dark:text-zinc-200">buddy-ai 会话粘性</span>
                  <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    显式 conversationId 在国际池内绑定账号（TTL 同池粘性口径）；默认关
                  </span>
                </span>
              </label>
            </div>

            {/* 伪流式（issue #213）：状态持久化保存，重启保留；开关样式对齐
                全局 API 管理「池级开关」范式——乐观更新 + 失败回滚，即时生效 */}
            <div className="mt-4">
              <div className="mb-2 flex items-center gap-2">
                <span className="text-sm font-medium">伪流式（断流自愈）</span>
                <span className="text-xs text-slate-400">
                  状态已持久化 · 重启保留 · 即时生效
                </span>
                <button
                  onClick={() => void loadPseudo()}
                  className="ml-auto shrink-0 rounded-md border border-slate-200 px-2 py-1 text-xs text-slate-600 transition hover:bg-slate-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                >
                  刷新
                </button>
              </div>
              {pseudoEnabled === null && (
                <p className="mb-1 text-[11px] leading-4 text-amber-600 dark:text-amber-400">
                  配置读取失败：已按默认（关闭）展示并置灰，点「刷新」重试即可操作
                </p>
              )}
              <label
                className={`flex items-start gap-2.5 rounded-md px-1.5 py-1 transition hover:bg-slate-100/60 dark:hover:bg-zinc-800/60 ${pseudoEnabled === null ? 'cursor-not-allowed opacity-60' : 'cursor-pointer'}`}
              >
                <input
                  type="checkbox"
                  className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                  checked={pseudoEnabled ?? false}
                  disabled={pseudoEnabled === null}
                  onChange={(e) => void togglePseudo(e.target.checked)}
                />
                <span className="min-w-0">
                  <span className="block text-xs text-slate-700 dark:text-zinc-200">
                    启用伪流式（buddy-ai 池）
                  </span>
                  <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    开启后客户端流式请求内部走聚合管线，成功后合成 SSE 下发；上游断流可无损换号重试
                  </span>
                </span>
              </label>
              <div className="mt-1.5 space-y-1">
                <div className="rounded-md px-1.5 py-1">
                  <div className="flex items-center justify-between gap-3">
                    <span className="text-xs text-slate-700 dark:text-zinc-200">换号重试预算</span>
                    <div className="flex items-center gap-2">
                      <input
                        type="number"
                        className="w-24 rounded-md border border-slate-200 bg-transparent px-2 py-1 text-right text-xs tabular-nums focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900"
                        min={0}
                        max={16}
                        step={1}
                        value={pseudoBudget ?? 0}
                        disabled={pseudoBudget === null}
                        onChange={(e) => {
                          const v = Number(e.target.value);
                          if (Number.isFinite(v)) setPseudoBudget(Math.min(16, Math.max(0, v)));
                        }}
                        onBlur={() => {
                          const clamped = Math.min(Math.max(Math.round(pseudoBudget ?? 0), 0), 16);
                          setPseudoBudget(clamped);
                          if (clamped !== savedPseudoRef.current.budget) void savePseudoParam('budget', clamped);
                        }}
                      />
                      <span className="w-8 shrink-0 text-[11px] text-slate-400">次</span>
                    </div>
                  </div>
                  <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    单请求换号重试次数上限；0 = 旧行为（重试机会 = 池内账号数）；失焦保存并持久化，即时生效
                  </p>
                </div>
                <div className="rounded-md px-1.5 py-1">
                  <div className="flex items-center justify-between gap-3">
                    <span className="text-xs text-slate-700 dark:text-zinc-200">keep-alive 间隔</span>
                    <div className="flex items-center gap-2">
                      <input
                        type="number"
                        className="w-24 rounded-md border border-slate-200 bg-transparent px-2 py-1 text-right text-xs tabular-nums focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900"
                        min={0}
                        max={60}
                        step={1}
                        value={pseudoKeepalive ?? 0}
                        disabled={pseudoKeepalive === null}
                        onChange={(e) => {
                          const v = Number(e.target.value);
                          if (Number.isFinite(v)) setPseudoKeepalive(Math.min(60, Math.max(0, v)));
                        }}
                        onBlur={() => {
                          const clamped = Math.min(Math.max(Math.round(pseudoKeepalive ?? 0), 0), 60);
                          setPseudoKeepalive(clamped);
                          if (clamped !== savedPseudoRef.current.keepalive) void savePseudoParam('keepalive', clamped);
                        }}
                      />
                      <span className="w-8 shrink-0 text-[11px] text-slate-400">秒</span>
                    </div>
                  </div>
                  <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    伪流式聚合等待期向客户端发 SSE 注释帧的间隔（两档共用）；0 = 关闭；失焦保存并持久化，即时生效
                  </p>
                </div>
                <div className="rounded-md px-1.5 py-1">
                  <div className="flex items-center justify-between gap-3">
                    <span className="text-xs text-slate-700 dark:text-zinc-200">首字降级阈值</span>
                    <div className="flex items-center gap-2">
                      <input
                        type="number"
                        className="w-24 rounded-md border border-slate-200 bg-transparent px-2 py-1 text-right text-xs tabular-nums focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900"
                        min={0}
                        max={60}
                        step={1}
                        value={pseudoTtft ?? 0}
                        disabled={pseudoTtft === null}
                        onChange={(e) => {
                          const v = Number(e.target.value);
                          if (Number.isFinite(v)) setPseudoTtft(Math.min(60, Math.max(0, v)));
                        }}
                        onBlur={() => {
                          const clamped = Math.min(Math.max(Math.round(pseudoTtft ?? 0), 0), 60);
                          setPseudoTtft(clamped);
                          if (clamped !== savedPseudoRef.current.ttft) void savePseudoParam('ttft', clamped);
                        }}
                      />
                      <span className="w-8 shrink-0 text-[11px] text-slate-400">秒</span>
                    </div>
                  </div>
                  <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    流式请求首字等待超过该秒数时改投聚合内核（短答仍真流式，慢请求获得断流保护）；0 = 关闭；失焦保存并持久化，即时生效
                  </p>
                </div>
              </div>
            </div>

            {/* 调度参数（per-pool 数值热参数，保存即热生效；0 = 关闭/不限） */}
            <div className="mt-4">
              <div className="mb-2 flex items-center gap-2">
                <Gauge size={15} className="text-brand-500" />
                <span className="text-sm font-medium">调度参数</span>
                <span className="text-xs text-slate-400">保存即热生效 · 0 表示关闭/不限</span>
              </div>
              <div className="space-y-3">
                {(
                  [
                    {
                      key: 'concurrency',
                      label: '账号并发上限',
                      unit: '并发',
                      min: 0,
                      max: 16,
                      value: aiConcurrency,
                      setValue: setAiConcurrency,
                      desc: '单账号在途请求数达到上限即让位其他账号（全部 busy 时取负载最小者）；0 = 不限',
                      save: (v: number) => ({ buddyAiAccountConcurrencyLimit: v }),
                    },
                    {
                      key: 'poolTtl',
                      label: '池粘性 TTL',
                      unit: '秒',
                      min: 0,
                      max: 86400,
                      value: poolTtl,
                      setValue: setPoolTtl,
                      // 审查修复（L29）：原文案「60s–24h」与输入框 min=0 矛盾，改为对齐 0 值语义
                      desc: '0 = 关闭池粘性；否则 TTL 内同会话路由同一账号（上游 KV cache 复用），有效范围 60–86400 秒',
                      save: (v: number) => ({ buddyAiPoolStickyTtlSecs: v }),
                    },
                    {
                      key: 'sessionTtl',
                      label: '会话粘性 TTL',
                      unit: '秒',
                      min: 0,
                      max: 86400,
                      value: aiSessionTtl,
                      setValue: setAiSessionTtl,
                      desc: '显式 conversationId 绑定账号的有效期',
                      save: (v: number) => ({ buddyAiStickyTtlSecs: v }),
                    },
                    {
                      key: 'hedge',
                      label: '宽渡对冲阈值',
                      unit: 'ms',
                      min: 0,
                      max: 8000,
                      value: aiHedgeMs,
                      setValue: setAiHedgeMs,
                      desc: '流式首字节超此时长即向第二账号发对冲请求，先出首字者胜；0 = 关闭（有效范围 1s-8s、与后端对齐）',
                      save: (v: number) => ({ buddyAiHedgeThresholdMs: v }),
                    },
                  ] as const
                ).map((item) => (
                  <div key={item.label} className="rounded-md px-1.5 py-1.5">
                    <div className="flex items-center justify-between gap-3">
                      <span className="text-xs text-slate-700 dark:text-zinc-200">{item.label}</span>
                      <div className="flex items-center gap-2">
                        <input
                          type="number"
                          className="w-24 rounded-md border border-slate-200 bg-transparent px-2 py-1 text-right text-xs tabular-nums focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900"
                          min={item.min}
                          max={item.max}
                          value={item.value}
                          onChange={(e) => {
                            const v = Number(e.target.value);
                            if (Number.isFinite(v)) item.setValue(v);
                          }}
                          onBlur={() => {
                            const clamped = Math.min(Math.max(Math.round(item.value || 0), item.min), item.max);
                            item.setValue(clamped);
                            // 审查修复（P3 同源）：值未变（含夹取后与上次落库相同）不重复保存；
                            // 保存成功才记入 ref，失败时下次失焦自动重试
                            void (async () => {
                              if (savedParamsRef.current[item.key] === clamped) return;
                              // flagsRef.current：不从渲染期闭包 flags 构造，防并发改动被陈旧快照整包回退
                              const ok = await saveFlags({ ...flagsRef.current, ...item.save(clamped) });
                              if (ok) savedParamsRef.current[item.key] = clamped;
                            })();
                          }}
                        />
                        <span className="w-8 shrink-0 text-[11px] text-slate-400">{item.unit}</span>
                      </div>
                    </div>
                    <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">{item.desc}</p>
                  </div>
                ))}
                {/* 账号保留剩余积分（issue #91 per-pool 化）：onBlur 即存，null=跟随全局 */}
                <div className="rounded-md px-1.5 py-1.5">
                  <div className="flex items-center justify-between gap-3">
                    <span className="text-xs text-slate-700 dark:text-zinc-200">账号保留剩余积分</span>
                    <div className="flex items-center gap-2">
                      <input
                        type="number"
                        className="w-24 rounded-md border border-slate-200 bg-transparent px-2 py-1 text-right text-xs tabular-nums focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900"
                        min={0}
                        step={1}
                        value={aiReserveCredits ?? reserveCreditsGlobal ?? 50}
                        onChange={(e) =>
                          // 清空 = 回置「跟随全局」而非误落 0（0 = 关闭本池过滤）；统一取整
                          setAiReserveCredits(
                            e.target.value === '' ? null : Math.max(0, Math.round(Number(e.target.value) || 0)),
                          )
                        }
                        onBlur={() => {
                          // 未编辑（仍为 null = 跟随全局）不保存：路过点击输入框不得把
                          // 「跟随全局」静默固化成显式值（对齐本页 savedParamsRef 范式）
                          if (aiReserveCredits === null) {
                            // 审查 N3 修复：清空输入（null）且 DB 仍有旧显式值时，
                            // onBlur 是唯一保存时机——追加 poolReserveReset 真清除
                            //（pool_set 不传键 = None = 保留原值，清空永远清不掉）
                            if (loadedAiReserveRef.current !== null) {
                              // fire 前提交清除语义（2026-12 复审 N3 结构缺陷 + docker
                              // 批审查 H1/M2 同点修复）：先捕获基线 → 置
                              // loadedAiReserveRef.current = null → 再发 reset——原实现
                              // reset 返回后才判定 ref===null，本地快照 ref 仍持旧值恒走
                              // 「写回旧值」分支，清空被静默撤销（DB 保留显式值、UI 显示
                              // 跟随全局）且每次 blur 重复 reset+写回循环。失败时恢复
                              // 基线以便下次失焦重试
                              const stale = loadedAiReserveRef.current;
                              const resetSeq = ++resetSeqRef.current;
                              loadedAiReserveRef.current = null;
                              // 基线失效同步提交（第4轮审查 FM-1）：fire 前置 NaN——
                              // 仅置 ref 不动 savedParamsRef 时，reset 往返窗口内用户
                              // 重输同值会被编辑分支「未编辑」守卫拦截不发 poolSet，
                              // reset 响应又因序号前进被丢弃 → DB=None、UI=V 分叉且
                              // 永不自愈（与按钮成功分支置 NaN 口径对齐；副作用仅
                              // reset 失败路径下次编辑多一次幂等写）
                              savedParamsRef.current.reserve = Number.NaN;
                              // reserve 保存序号守卫（docker 批审查修复）：快速
                              // blur+save 乱序时旧响应不得把基线 ref 与 DB 双双
                              // 停在旧值——仅最新序号允许写基线/恢复
                              const seq = ++reserveSaveSeqRef.current;
                              void (async () => {
                                try {
                                  const g = await api.apiServer.poolReserveReset('buddy-ai');
                                  if (seq !== reserveSaveSeqRef.current) return;
                                  // 乱序收敛（审查 N3 补充）：reset 在途时用户已重新输入
                                  // 并失焦保存（loadedAiReserveRef 已更新为新值）——本次
                                  // reset 结果作废，把最新编辑值补发落库，否则会把刚存的
                                  // 显式值清掉、UI 与 DB 分叉。后发 reset#2 已把本 reset#1
                                  // 的清除意图接管（序号更小 = 过期），恢复旧值会撤销 #2
                                  // 的清空意图，同样作废
                                  if (resetSeq !== resetSeqRef.current) return;
                                  if (loadedAiReserveRef.current === null) {
                                    // reset 成功基线失效（M2 + 基线同步 Low，同一守卫
                                    // 双注释合并）：置 NaN 防用户再输同值被「未编辑」
                                    // 守卫拦截不保存 → DB=全局、UI=X 分叉；NaN = 无
                                    // 已保存显式值基线
                                    savedParamsRef.current.reserve = Number.NaN;
                                    setReserveCreditsGlobal(g);
                                    pushToast('success', `BuddyAI 国际池保留积分已恢复跟随全局（当前全局 ${g}）`);
                                  } else {
                                    const latest = loadedAiReserveRef.current;
                                    const ok = await saveFlags({
                                      ...flagsRef.current,
                                      buddyAiReserveCredits: latest,
                                    });
                                    if (ok && seq === reserveSaveSeqRef.current) {
                                      savedParamsRef.current.reserve = latest;
                                    }
                                  }
                                } catch (err) {
                                  // 恢复基线以便下次失焦重试：仅当代序未被后发 reset
                                  // 接管、且用户未并发输入新值（ref 仍为 null）时回写——
                                  // ref 已被后续操作归位时不得覆盖
                                  if (resetSeq === resetSeqRef.current && loadedAiReserveRef.current === null) {
                                    loadedAiReserveRef.current = stale;
                                  }
                                  // toast 同受 seq 守卫（对抗审查修复）：陈旧 reset 失败
                                  // 提示不得在用户后续操作已成功后延迟弹出
                                  if (seq === reserveSaveSeqRef.current) {
                                    pushToast('error', `清除保留积分显式值失败：${String(err)}`);
                                  }
                                }
                              })();
                            }
                            return;
                          }
                          const clamped = Math.max(0, Math.round(aiReserveCredits));
                          setAiReserveCredits(clamped);
                          loadedAiReserveRef.current = clamped;
                          void (async () => {
                            // 「未编辑」守卫先于 seq 自增（第4轮审查 FL-1）：守卫提前
                            // return（本次 blur 无保存动作）不得前进序号——否则按钮
                            // reset 在途时 focus+blur 略过输入框即作废 reset 成功分支
                            //（UI/DB 分叉且无提示）；守卫命中不参与序号竞争
                            if (savedParamsRef.current.reserve === clamped) return;
                            const seq = ++reserveSaveSeqRef.current;
                            // flagsRef.current（docker 批审查修复）：不从渲染期闭包
                            // flags 构造，防 reset 在途期间并发改动被陈旧快照整包回退
                            const ok = await saveFlags({
                              ...flagsRef.current,
                              buddyAiReserveCredits: clamped,
                            });
                            if (ok && seq === reserveSaveSeqRef.current) savedParamsRef.current.reserve = clamped;
                          })();
                        }}
                      />
                      <span className="w-8 shrink-0 text-[11px] text-slate-400">积分</span>
                      {aiReserveCredits !== null && (
                        <button
                          type="button"
                          className="text-[11px] text-slate-400 hover:text-brand-500 disabled:cursor-not-allowed disabled:opacity-50"
                          title="立即清除本池显式值，恢复跟随全局默认"
                          // 并发禁用（docker 批审查修复）：与 in-flight 保存并发时旧
                          // 显式值可覆盖刚落库的值；reserveSaving 置位期间禁点
                          disabled={reserveSaving || saving}
                          onClick={() => {
                            // 点击按钮必先触发 blur（焦点转移）→ ref 已被 onBlur 同步
                            // 置为当前编辑值（或 load 时已置为 DB 显式值），恒非 null
                            //——「ref !== null」不能用作乱序判定（复审 H-1：上轮守卫
                            // 恒真使按钮实际失效，DB 已清而 UI 不清）。改用点击时快照
                            // 比对：reset 返回时 ref 与点击时不同 = 在途期间用户有新
                            // 失焦动作接管，本次收敛让位；相同 = 正常清除，走 UI 收敛
                            const refAtClick = loadedAiReserveRef.current;
                            const resetSeq = ++resetSeqRef.current;
                            setReserveSaving(true);
                            void (async () => {
                              try {
                                const g = await api.apiServer.poolReserveReset('buddy-ai');
                                if (resetSeq !== resetSeqRef.current) return;
                                if (loadedAiReserveRef.current !== refAtClick) {
                                  pushToast('success', 'BuddyAI 国际池保留积分已由最新输入接管（跳过本次恢复跟随全局）');
                                  return;
                                }
                                setAiReserveCredits(null);
                                loadedAiReserveRef.current = null;
                                savedParamsRef.current.reserve = Number.NaN;
                                setReserveCreditsGlobal(g);
                                pushToast('success', `BuddyAI 国际池保留积分已恢复跟随全局（当前全局 ${g}）`);
                              } catch (err) {
                                if (resetSeq === resetSeqRef.current) {
                                  pushToast('error', `清除失败：${String(err)}`);
                                }
                              } finally {
                                // 无条件复位（对抗审查修复）：reserveSaving 归按钮所有，
                                // 若带 seq 守卫，按钮 reset 在途时用户 blur 触发保存链使
                                // seq 前进，旧响应返回后守卫失败跳过复位 → 按钮永久禁用
                                // 直到刷新。seq 守卫仅保留给业务 state 写入
                                setReserveSaving(false);
                              }
                            })();
                          }}
                        >
                          恢复跟随全局
                        </button>
                      )}
                    </div>
                  </div>
                  <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                    剩余积分低于或等于该值的账号暂停参与 buddy-ai 池调度；0 = 关闭
                    {aiReserveCredits === null && reserveCreditsGlobal !== null
                      ? `（未单独设置，当前跟随全局 ${reserveCreditsGlobal}）`
                      : ''}
                  </p>
                </div>
              </div>
            </div>
            <div className="mt-3 rounded-md bg-slate-50 px-3 py-2 text-[11px] leading-4 text-slate-500 dark:bg-zinc-900 dark:text-zinc-400">
              隔离说明：buddy-ai 档账号池 / 凭证存储（buddy-ai vault 命名空间）/ 模型冷却 /
              用量记账（buddy_ai_days）/ 清洗模板全部独立于国内 Buddy 档。
            </div>
          </div>
        </div>

        {/* 右列：同步官网模型（对齐国内「同步官网模型」卡） */}
        <div className="card lg:col-span-6">
          <div className="border-b border-slate-100 px-4 py-3 dark:border-zinc-800">
            <div className="flex items-center justify-between gap-2">
              <div className="text-sm font-medium">
                同步官网模型
                <span className="ml-2 text-xs font-normal text-slate-400">共 {catalog.length} 个</span>
              </div>
              <button
                className="btn-outline shrink-0 inline-flex items-center gap-1.5 text-xs"
                disabled={catalogSyncing}
                onClick={() => {
                  setCatalogSyncing(true);
                  api.buddyai
                    .catalogSync()
                    .then((n) => pushToast('success', `Intl 模型目录已同步（${n} 个模型）`))
                    .catch((e) => pushToast('error', `目录同步失败：${String(e).slice(0, 140)}`))
                    .finally(() => {
                      setCatalogSyncing(false);
                      void refreshCatalog();
                    });
                }}
              >
                <RefreshCw size={12} className={catalogSyncing ? 'animate-spin' : ''} /> 同步官网模型
              </button>
            </div>
            <p className="mt-1 text-[11px] text-slate-500">
              直连官网 /v3/config 拉取模型与积分倍率（启动时自动刷新 · 失败回落静态兜底）；积分倍率与官方客户端一致。
            </p>
          </div>

          {/* 每日定时同步行（checkbox + time 即改即存） */}
          <div className="flex flex-wrap items-center gap-2 px-4 py-3 text-xs">
            <label className="flex cursor-pointer items-center gap-2">
              <input
                type="checkbox"
                checked={catalogTask.enabled}
                onChange={(e) => void saveCatalogTask({ ...catalogTask, enabled: e.target.checked })}
              />
              每日定时同步
            </label>
            <input
              type="time"
              value={catalogTask.hhmm}
              onChange={(e) => void saveCatalogTask({ ...catalogTask, hhmm: e.target.value || '05:55' })}
              disabled={!catalogTask.enabled}
              className="input h-8 !w-28 text-sm"
            />
            <span className="text-[11px] text-slate-400">每天 {catalogTask.hhmm || '05:55'} 自动同步（应用运行期间）</span>
          </div>

          {/* 模型目录表格 */}
          <div className="overflow-x-auto px-4 pb-4">
            {catalog.length === 0 ? (
              <p className="py-6 text-center text-xs text-slate-400">目录未加载，点上方「同步官网模型」拉取。</p>
            ) : (
              <table className="w-full min-w-[620px] text-sm">
                <thead>
                  <tr className="border-b border-slate-100 text-left text-xs text-slate-400 dark:border-zinc-800">
                    <th className="py-2 pr-3 font-medium">模型 ID</th>
                    <th className="py-2 pr-3 font-medium">展示名</th>
                    <th className="py-2 pr-3 font-medium">厂商</th>
                    <th className="py-2 pr-3 font-medium">积分倍率</th>
                    <th className="py-2 pr-3 font-medium">思考档位</th>
                    <th className="py-2 pr-3 font-medium">上下文</th>
                    <th className="py-2 text-center font-medium">图片支持</th>
                  </tr>
                </thead>
                <tbody>
                  {catalog.map((m) => (
                    <tr key={m.id} className="border-b border-slate-50 last:border-0 dark:border-zinc-800/50">
                      <td className="py-2 pr-3 font-mono text-xs">{m.id}</td>
                      <td className="py-2 pr-3 text-xs">{m.display || m.id}</td>
                      <td className="py-2 pr-3 text-xs text-slate-500">
                        {vendorMap.get(m.id) || inferVendor(m.id) || '—'}
                      </td>
                      <td className="py-2 pr-3 text-xs tabular-nums text-amber-600 dark:text-amber-400">
                        {m.rate != null ? m.rate.toFixed(2) : '—'}
                      </td>
                      <td className="py-2 pr-3 text-xs text-slate-500">
                        {m.supported_efforts?.length ? m.supported_efforts.join(' / ') : '—'}
                      </td>
                      <td className="py-2 pr-3 text-xs tabular-nums text-slate-500">
                        {m.context_length > 0 ? `${Math.round(m.context_length / 1000)}k` : '—'}
                      </td>
                      <td className="py-2 text-center text-xs">
                        {m.supports_image ? (
                          <span className="font-semibold text-emerald-600 dark:text-emerald-400">✓</span>
                        ) : (
                          <span className="text-slate-400 dark:text-zinc-500">✗</span>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
