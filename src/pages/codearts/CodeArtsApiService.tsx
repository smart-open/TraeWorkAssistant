import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, Activity, Eraser, Save, Layers, Pencil, Download, ToggleLeft, Gauge, Copy } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import { Badge, Modal, Spinner, StatCard } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { withMinDelay } from '../../lib/delay';
import { copyText } from '../../lib/clipboard';
import { buildModelCopySnippet } from '../../components/api/clientExamples';
import { PoolHealthBadges, rfc3339ToUnixSecs } from '../../components/api/PoolHealthBadges';
import type {
  ApiServiceStatus,
  ApiPoolFile,
  CodeartsAccountView,
  PoolStatus,
  TagView,
  TraeModelMeta,
  UnifiedModel,
  UsageDayView,
  GroupView,
} from '../../types';

/**
 * CodeArts · 资源调度（华为云码道，国内站；布局对齐 Trae · 资源调度页 §6.1）
 *
 * 页内仅保留本应用资源级内容（自上而下）：积分说明条 / 池指标行 / 左列账号池选择 /
 * 右列模型目录（CodeArts 源，倍率 + 思考强度列）。模型目录数据源为统一目录聚合
 * （api.apiServer.unifiedModels 过滤 codearts 源），行内「编辑」弹框维护 L1 人工
 * 覆盖层（trae_model_meta_set/clear，聚合层对纯 codearts 条目同样生效）。
 * 池开关 / 入池白名单 / 分组·标签筛选 / 调度参数与 Trae 页同构，保存即热应用。
 */

/** 思考档位选项（编辑弹框多选，顺序固定） */
const EFFORT_OPTIONS = ['low', 'medium', 'high'] as const;

/** 表单数值解析：空串 → null（未设置）；非法数字或负数返回 NaN 由调用方拦截 */
const numOrNull = (s: string) => {
  const t = s.trim();
  if (t === '') return null;
  const n = Number(t);
  // 倍率/上下文/max_tokens 均无负值语义；min="0" 只约束 spinner，需在保存侧拦截
  return Number.isFinite(n) && n >= 0 ? n : NaN;
};

export default function CodeArtsApiService() {
  const toast = useAppStore((s) => s.pushToast);
  const [status, setStatus] = useState<ApiServiceStatus | null>(null);
  const [poolStatus, setPoolStatus] = useState<PoolStatus[]>([]);
  // 入池白名单（null = 未加载/加载失败，防误清空）；分组/标签筛选取共享定义
  const [enabledUids, setEnabledUids] = useState<Set<string> | null>(null);
  const [poolGroups, setPoolGroups] = useState<Set<string>>(new Set());
  const [poolTags, setPoolTags] = useState<Set<string>>(new Set());
  const [tagDefs, setTagDefs] = useState<TagView[]>([]);
  // CodeArts 池开关与专属调度参数（与 Trae/Buddy 互不共享）
  const [caEnabled, setCaEnabled] = useState(false);
  const [caStickyEnabled, setCaStickyEnabled] = useState(true);
  const [caConcurrency, setCaConcurrency] = useState(3);
  const [caPoolStickyTtl, setCaPoolStickyTtl] = useState(300);
  const [caStickyTtl, setCaStickyTtl] = useState(1800);
  const [caHedgeMs, setCaHedgeMs] = useState(8000);
  // CodeArts 池保留积分显式值（issue #91 per-pool 化）：null = 跟随全局 dispatch_policy
  const [caReserveCredits, setCaReserveCredits] = useState<number | null>(null);
  const [reserveCreditsGlobal, setReserveCreditsGlobal] = useState<number | null>(null);
  // 加载自后端的显式值快照（审查 N3 修复）：保存时判定「编辑态 null + DB 显式值
  // 在位」→ 追加 poolReserveReset 真清除（pool_set 的 None = 保留原值语义下清空
  // 输入永远清不掉 DB 旧值）
  const loadedCaReserveRef = useRef<number | null>(null);
  const [poolFile, setPoolFile] = useState<ApiPoolFile | null>(null);
  const [groups, setGroups] = useState<GroupView[]>([]);
  const [savingPool, setSavingPool] = useState(false);
  // 池保留积分 reset 按钮 in-flight（docker 批审查修复）：并发禁用防与保存链交错
  const [reserveResetSaving, setReserveResetSaving] = useState(false);
  const [clearingCooldowns, setClearingCooldowns] = useState(false);
  const [cooldownConfirm, setCooldownConfirm] = useState(false);
  const [metaClearConfirm, setMetaClearConfirm] = useState(false);
  const [refreshingPool, setRefreshingPool] = useState(false);
  // 当日活跃账号数据源（今日用量桶的账号维度计数）
  const [usage, setUsage] = useState<UsageDayView[]>([]);
  const [accounts, setAccounts] = useState<CodeartsAccountView[]>([]);

  // ---- 模型目录（codearts 源） ----
  const [models, setModels] = useState<UnifiedModel[]>([]);
  const [loadingModels, setLoadingModels] = useState(false);
  const [syncingModels, setSyncingModels] = useState(false);
  // 定时同步配置（codearts_catalog_sync_enabled/hhmm 存 app Settings，独立部分保存）
  const [modelsSyncCfg, setModelsSyncCfg] = useState({ enabled: true, hhmm: '05:58' });
  const [savingModelsSyncCfg, setSavingModelsSyncCfg] = useState(false);
  // 编辑弹框（null = 关闭；表单留空 = 未设置，交由目录同步值兜底）
  const [editing, setEditing] = useState<UnifiedModel | null>(null);
  const [fLabel, setFLabel] = useState('');
  const [fRate, setFRate] = useState('');
  const [fEfforts, setFEfforts] = useState<Set<string>>(new Set());
  const [fContext, setFContext] = useState('');
  const [fMaxTokens, setFMaxTokens] = useState('');
  const [fImage, setFImage] = useState<'' | 'true' | 'false'>('');
  const [fEnabled, setFEnabled] = useState<'' | 'true' | 'false'>('');
  const [savingMeta, setSavingMeta] = useState(false);
  const [clearingMeta, setClearingMeta] = useState(false);
  const [loadingMeta, setLoadingMeta] = useState(false);

  // F-83：网关端口（模型目录逐行复制片段使用；取不到回退默认 7864）
  const [gwPort, setGwPort] = useState(7864);

  useEffect(() => {
    void loadPool();
    void refreshStatus();
    void loadGroups();
    void loadTodayUsage();
    void loadModels();
    void loadAccounts();
    api.apiServer.gatewaySettingsGet().then((s) => setGwPort(s.port)).catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** F-83（issue #174）：模型目录逐行复制 base_url / API Key / 模型名三字段片段 */
  const copyModelConfig = async (id: string) => {
    if (await copyText(buildModelCopySnippet(gwPort, id))) {
      toast('success', `已复制 ${id} 的接入配置（接口地址 / API Key / 模型 ID）`);
    } else {
      toast('error', '复制失败');
    }
  };

  // 当日用量（query_recent 含今日；仅用于「活跃账号」指标）
  const loadTodayUsage = useCallback(async () => {
    try {
      setUsage(await api.apiServer.codeArtsUsageStats(1));
    } catch {
      /* 加载失败按无数据处理 */
    }
  }, []);

  // 统一模型目录：仅过滤 sources 含 codearts 池的条目（聚合视图实时派生）
  const loadModels = useCallback(
    async (manual = false) => {
      setLoadingModels(true);
      try {
        const list = await withMinDelay(api.apiServer.unifiedModels(), 250);
        setModels(list.filter((m) => m.sources.some((s) => s.pool === 'codearts')));
      } catch {
        // 初始化失败静默保留空列表；手动点击刷新失败需给出提示
        if (manual) toast('error', '加载模型目录失败，请重试');
      } finally {
        setLoadingModels(false);
      }
    },
    [toast],
  );

  // 同步码道模型目录（codearts_catalog_sync）；L1 人工覆盖层不受同步影响。
  // n=0 说明同步链路未产出模型（凭证缺失/官方无记录），错误已在后端透传为 Err，
  // 此处仅兜底提示避免「已同步（0 个）」的误导性成功文案
  const syncModels = async () => {
    if (syncingModels) return;
    setSyncingModels(true);
    try {
      const n = await withMinDelay(api.apiServer.codeArtsCatalogSync(), 500);
      if (n === 0) {
        toast('error', '同步完成但未获取到模型：请确认账号管理中已有登录成功的 CodeArts 账号');
      } else {
        toast('success', `码道模型已同步（${n} 个，人工维护值不受影响）`);
      }
      await loadModels();
    } catch (err) {
      toast('error', `同步码道模型失败：${String(err).slice(0, 160)}`);
    } finally {
      setSyncingModels(false);
    }
  };

  // 定时同步配置加载（app Settings；失败静默保留默认值）
  useEffect(() => {
    api.misc
      .settingsGet()
      .then((s) => setModelsSyncCfg({ enabled: s.codearts_catalog_sync_enabled ?? true, hhmm: s.codearts_catalog_sync_hhmm || '05:58' }))
      .catch(() => {});
  }, []);

  // 定时同步配置保存：settings_set 真 patch 语义，只写本卡两个字段
  const saveModelsSyncCfg = async () => {
    setSavingModelsSyncCfg(true);
    try {
      await withMinDelay(
        api.misc.settingsSet({
          codearts_catalog_sync_enabled: modelsSyncCfg.enabled,
          codearts_catalog_sync_hhmm: modelsSyncCfg.hhmm.trim() || '05:58',
        }),
        400,
      );
      toast(
        'success',
        modelsSyncCfg.enabled ? `已保存：每天 ${modelsSyncCfg.hhmm || '05:58'} 自动同步码道模型` : '已关闭定时同步（仅手动同步）',
      );
    } catch (err) {
      toast('error', `保存失败：${String(err)}`);
    } finally {
      setSavingModelsSyncCfg(false);
    }
  };

  // 轮询序号（竞态防护）：3s 轮询响应慢于间隔时两轮并发，后发先至的陈旧响应会覆盖新状态
  const refreshSeq = useRef(0);
  // 池快照序号（审查修复③，双守卫）：loadPool 与保存回读两路 poolFile 写者共用
  // poolLoadSeq 时间轴，每次发起自增，仅最新发起者可写——回读发起晚于 poolSet
  // 落库必新于在途加载快照（自增即令其过期），堵「旧快照晚到覆盖新值」；
  // poolSaveSeq 单独约束保存回读：被后续保存取代的回读不得落池
  const poolLoadSeq = useRef(0);
  const poolSaveSeq = useRef(0);
  const refreshStatus = useCallback(async () => {
    const seq = ++refreshSeq.current;
    try {
      const s = await api.apiServer.status();
      if (seq !== refreshSeq.current) return;
      setStatus(s);
      if (s.running) {
        try {
          const ps = await api.apiServer.codeArtsPoolStatus();
          if (seq === refreshSeq.current) setPoolStatus(ps);
        } catch {
          /* ignore */
        }
      } else if (seq === refreshSeq.current) {
        setPoolStatus([]);
      }
    } catch {
      /* ignore */
    }
  }, []);

  useEffect(() => {
    if (!status?.running) return;
    const id = setInterval(() => void refreshStatus(), 3000);
    return () => clearInterval(id);
  }, [status?.running, refreshStatus]);

  const loadAccounts = useCallback(async () => {
    try {
      setAccounts(await api.codearts.accountsList());
    } catch {
      /* 保留空列表 */
    }
  }, []);

  const loadPool = async (manual = false) => {
    const seq = ++poolLoadSeq.current;
    setRefreshingPool(true);
    try {
      const pool = await withMinDelay(api.apiServer.poolList());
      // 过期加载早退（序号守卫）：新加载已发起，旧快照不得覆盖新数据
      if (seq !== poolLoadSeq.current) return;
      setPoolFile(pool);
      setEnabledUids(new Set(pool.codearts_enabled_uids ?? []));
      setPoolGroups(new Set(pool.codearts_group_ids ?? []));
      setPoolTags(new Set(pool.codearts_tag_ids ?? []));
      setCaEnabled(pool.codearts_enabled ?? false);
      // per-pool 调度参数回显（缺省对齐后端 serde default：并发 3 / 池粘性 300s /
      // 会话粘性 1800s / 对冲 8s）
      // 回退值与后端 serde 默认一致：粘性默认开（保上游 prompt cache），
      // 并发上限默认 3（= 码道每账号会话名额数）
      setCaStickyEnabled(pool.codearts_sticky_enabled ?? true);
      setCaConcurrency(pool.codearts_account_concurrency_limit ?? 3);
      setCaPoolStickyTtl(pool.codearts_pool_sticky_ttl_secs ?? 300);
      setCaStickyTtl(pool.codearts_sticky_ttl_secs ?? 1800);
      setCaHedgeMs(pool.codearts_hedge_threshold_ms ?? 8_000);
      // CodeArts 池保留积分回显（issue #91 per-pool 化）：null = 跟随全局（回显全局生效值）
      setCaReserveCredits(pool.codearts_reserve_credits ?? null);
      loadedCaReserveRef.current = pool.codearts_reserve_credits ?? null;
      api.apiServer
        .dispatchPolicyGet()
        .then((p) => setReserveCreditsGlobal(p.reserve_credits))
        .catch(() => {});
    } catch {
      // 初始化加载失败静默保留空列表；手动点击刷新失败需给出提示
      if (manual) toast('error', '加载账号池失败，请重试');
    } finally {
      // 仅当前序号才收 refreshingPool（过期请求早退时不抢最新请求的进行中态）
      if (seq === poolLoadSeq.current) setRefreshingPool(false);
    }
  };

  // 分组列表（供账号池分组筛选使用）+ 共享标签定义（标签筛选 chips）。
  // 必须用 sharedList（共享分组全池并集）：本池 groups_list 只读 Trae
  // group_members 表，ca- 账号（group_id 并入 codearts_accounts 行）恒不在列，
  // 分组筛选预览会把全部 CodeArts 账号误判「筛选外」（勾选分组后预览恒空集）
  const loadGroups = async () => {
    try {
      // 审查修复（major ⑥）：groups.list 仅返回 Trae group_members 成员分组，
      // CodeArts（ca- uid）账号不在其列——分组筛选下拉永远筛不到 CodeArts 分组；
      // 与 BuddyAiApiService 同款改用 sharedList（含跨池 sharedList 成员）
      setGroups(await api.groups.sharedList());
    } catch {
      /* 保留空列表 */
    }
    try {
      setTagDefs(await api.tags.list());
    } catch {
      /* 保留空列表 */
    }
  };

  // 分组筛选实时预览：按当前勾选 + 所选分组即时计算将纳入池中的账号（保存后热重载即时生效）
  const groupUidSets = useMemo(
    // CodeArts 账号以 ca- id 参与共享分组（uids 即共享分组成员表）
    () => groups.map((g) => ({ id: g.id, uids: new Set(g.uids ?? []) })),
    [groups],
  );
  const tagUidSets = useMemo(
    () => tagDefs.map((t) => ({ id: t.id, uids: new Set(t.uids ?? []) })),
    [tagDefs],
  );
  // 判断账号在当前分组∩标签筛选下是否参与调度（组空=不限组，标签空=不限标签）
  const inPoolFilter = (uid: string) =>
    (poolGroups.size === 0 || groupUidSets.some((g) => poolGroups.has(g.id) && g.uids.has(uid))) &&
    (poolTags.size === 0 || tagUidSets.some((t) => poolTags.has(t.id) && t.uids.has(uid)));
  const poolPreview = useMemo(() => {
    if (!enabledUids || (poolGroups.size === 0 && poolTags.size === 0)) {
      return { inPool: enabledUids?.size ?? 0, excluded: 0 };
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
      const next = new Set<string>(prev ?? new Set<string>());
      if (next.has(uid)) next.delete(uid);
      else next.add(uid);
      return next;
    });
  };

  const savePool = async () => {
    // 池配置未加载时禁止保存：enabledUids/poolGroups/poolTags 依赖 poolList 快照，
    // poolFile=null（加载失败）时 state 保持空集，保存会把 CodeArts 池成员与
    // 分组/标签筛选全部清空（与 Trae/Buddy 页同款防护）
    if (!poolFile) {
      toast('error', '池配置未加载，无法保存（请先刷新重试）');
      return;
    }
    setSavingPool(true);
    try {
      // 调度策略已收口至全局 API 管理「调度策略中心」，本页只保存成员/分组/本池开关
      // 与 CodeArts 池专属调度参数（未传字段后端保留原值，保存后运行中热生效）。
      // 第一参数是 Trae 池白名单（pool_set 的 uids 无条件覆盖语义），必须透传既有
      // enabled_uids 原值，否则会把 Trae 池清空导致其无法调度（fail-closed）。
      await withMinDelay(
        api.apiServer.poolSet(poolFile.enabled_uids ?? [], undefined, undefined, {
          codeartsEnabled: caEnabled,
          codeartsTagIds: [...poolTags],
          codeartsGroupIds: [...poolGroups],
          codeartsAccountConcurrencyLimit: caConcurrency,
          codeartsPoolStickyTtlSecs: caPoolStickyTtl,
          codeartsStickyTtlSecs: caStickyTtl,
          codeartsStickyEnabled: caStickyEnabled,
          codeartsHedgeThresholdMs: caHedgeMs,
          ...(caReserveCredits !== null ? { codeartsReserveCredits: caReserveCredits } : {}),
          codeartsUids: [...(enabledUids ?? new Set())],
        }),
      );
      // 保留积分：编辑态 null 时 pool_set 的 None = 保留原值，DB 旧显式值清不掉——
      // 检测「编辑态 null + 加载快照有显式值」时追加 poolReserveReset 真清除。
      // reset 失败仅提示，不影响本次保存成功的其余字段。
      // 顺序（2026-12 合并审查 M1，对齐 Buddy 页）：reset 检测必须在 ref=编辑态
      // 之前、用加载时 ref 判定——原实现 ref=编辑态先落 + 回读覆盖在前，两次
      // poolList 回读都失败时 ref 停在编辑态 null，reset 被跳过且后续 null 保存
      // 永不再触发（ref=null 恒假），DB 旧显式值滞留生效而 UI 显示跟随全局，
      // 静默分叉到刷新
      let caReserveResetOk = true;
      if (caReserveCredits === null && loadedCaReserveRef.current !== null) {
        try {
          const g = await api.apiServer.poolReserveReset('codearts');
          loadedCaReserveRef.current = null;
          setReserveCreditsGlobal(g);
          toast('success', `CodeArts 池保留积分显式值已清除，恢复跟随全局（当前全局 ${g}）`);
        } catch (err) {
          caReserveResetOk = false;
          toast('error', `清除保留积分显式值失败（其余配置已保存）：${String(err)}`);
        }
      }
      // 保留积分快照次序（复审 Low-1，对齐 Buddy 页）：编辑态先落 ref（本次保存
      // 即落库真值），回读真值再覆盖。reset 失败时保留 ref 旧值（非 null，DB
      // 亦仍持旧显式值）——下次「编辑态 null」保存仍能检出重试清除，不因本句
      // 无条件置 null 而永久丢失检测（二轮审查 M1 补强）；回读成功后以 DB 真值
      // 覆盖，与保留值一致收敛
      if (caReserveResetOk) {
        loadedCaReserveRef.current = caReserveCredits;
      }
      // 保存成功后回读池文件快照（docker 批审查修复，H-3/M-3 同款）：页面常驻期间
      // 他端改过池配置（含 poolFile.enabled_uids 透传项与 *_reserve_credits 显式值）
      // 时，本页旧快照下次保存会原样回传覆盖——回读保鲜 poolFile 并同步显式值快照。
      // 必须在上方 ref=编辑态 之后执行（对抗审查修复：回读在前会被编辑态覆盖，
      // M-3 防误清他端值在本页失效；对齐 Buddy 页先本地后回读顺序，回读最后写入
      // 收敛 DB 真值。try/catch 吞错：回读失败不阻塞保存结果，下次刷新自愈）
      // 序号守卫（审查修复③，双守卫）：回读发起即自增 poolLoadSeq——在途手动
      // 加载的快照发起早于 poolSet 落库，晚于回读 resolve 时不得用旧快照覆盖
      // 落库后真值；poolSaveSeq 保证仅最新一次保存的回读可落池
      const lseq = ++poolLoadSeq.current;
      const sseq = ++poolSaveSeq.current;
      try {
        const pf = await api.apiServer.poolList();
        if (lseq === poolLoadSeq.current && sseq === poolSaveSeq.current) {
          setPoolFile(pf);
          loadedCaReserveRef.current = pf.codearts_reserve_credits ?? null;
          // 回读接管刷新收口（审查修复，对齐 BuddyAi 页范式）：lseq 自增已令
          // 在途 loadPool 过期，其 finally 守卫不再清 refreshingPool，由本回读负责
          setRefreshingPool(false);
        }
      } catch {
        if (lseq === poolLoadSeq.current && sseq === poolSaveSeq.current) setRefreshingPool(false);
        /* 快照同步失败不阻塞保存结果，下次刷新自愈 */
      }
      toast('success', `账号池已更新（CodeArts 池${caEnabled ? '启用' : '停用'}，服务运行中即时生效）`);
    } catch (err) {
      toast('error', `保存账号池失败：${String(err)}`);
    } finally {
      setSavingPool(false);
    }
  };

  // ---- 模型元数据编辑（L1 覆盖层） ----

  // 打开弹框：回显 L1 人工值（metaGet 读取 data/trae_model_meta.json，跨会话可回显）；
  // 读取失败时全表单留空 = 交由目录同步值兜底（绝不把聚合值当人工值回填）。
  // editReqRef 自增序号令牌：快速连点/同一模型快速重开时仅最后一次请求回填。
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
    const meta: TraeModelMeta = {
      label: fLabel.trim() || null,
      rate,
      // 未勾选任何档位 = 未设置（交由目录同步值兜底），不落空数组
      efforts: fEfforts.size > 0 ? EFFORT_OPTIONS.filter((e) => fEfforts.has(e)) : null,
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

  // 清除人工值 → 恢复目录同步值
  const clearMeta = async () => {
    if (!editing) return;
    setClearingMeta(true);
    try {
      await withMinDelay(api.apiServer.metaClear(editing.id), 300);
      toast('success', `已清除 ${editing.id} 人工元数据，恢复目录同步值`);
      setEditing(null);
      await loadModels();
    } catch (err) {
      toast('error', `清除失败：${String(err)}`);
    } finally {
      setClearingMeta(false);
    }
  };

  const running = status?.running ?? false;
  const poolCount = enabledUids?.size ?? 0;

  // 池指标：可用 = 健康且未冷却（仅运行中可得实时值）；活跃 = 当日被调度使用；池内 = 入池白名单
  const todayKey = new Date().toLocaleDateString('sv-SE');
  const availableCount = running
    ? poolStatus.filter((p) => !p.cooling && !p.disabled).length
    : null;
  const activeToday =
    usage.find((d) => d.date === todayKey)?.accounts.filter((a) => a.requests > 0).length ?? 0;

  // AK/SK 账号积分总余额（说明条右上展示；缺省按 0 计）
  const totalCredits = useMemo(
    () => accounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0),
    [accounts],
  );

  // 输入框通用样式（沿用页面表单惯例）
  const inputCls =
    'h-7 w-full rounded-md border border-slate-200 bg-white px-2 text-xs text-slate-700 outline-none focus:border-brand-400 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200';
  // 元数据编辑弹框专用：metaGet 回填期间输入禁用并降透明度提示
  const metaInputCls = loadingMeta ? `${inputCls} opacity-60` : inputCls;

  return (
    <div>
      <PageHeader
        title="CodeArts · 资源调度"
        desc="华为云码道（国内站）AK/SK 账号池 · SDK-HMAC-SHA256 签名 · 资源提供给API网关使用"
        actions={
          <button className="btn-outline" onClick={() => void refreshStatus()}>
            <RefreshCw size={15} /> 刷新
          </button>
        }
      />

      {/* 积分说明条（资源级）：CodeArts 套餐积分按模型倍率消耗 */}
      <div className="rounded-xl border border-sky-300/70 bg-sky-50/80 px-3.5 py-2.5 dark:border-sky-700/40 dark:bg-sky-900/10">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs font-semibold text-sky-800 dark:text-sky-200">积分体系说明</span>
          <span className="rounded bg-sky-200 px-1.5 py-0.5 text-[10px] font-medium text-sky-700 dark:bg-sky-700/50 dark:text-sky-100">
            本服务消耗套餐积分
          </span>
        </div>
        <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-slate-500 dark:text-zinc-400">
          <span>
            CodeArts 套餐积分：账号录入后自动按日拉取余额，各模型按倍率消耗；账号池轮换消耗各账号积分，冷却与禁用规则同现有实现。上游接口{' '}
            <code className="font-mono text-sky-700 dark:text-sky-300">/v1/model/builtin</code> 目录 + SDK-HMAC-SHA256 签名直连。
          </span>
          <span className="ml-auto">
            当前全部账号套餐积分总余额：
            <span className="font-bold tabular-nums text-sky-700 dark:text-sky-300">
              {totalCredits.toLocaleString('zh-CN', { maximumFractionDigits: 0 })}
            </span>
          </span>
        </div>
      </div>

      {/* 池指标行 */}
      <div className="mt-5 grid grid-cols-3 gap-3">
        <StatCard
          label="可用账号数"
          value={availableCount ?? '—'}
          tone="green"
          hint={running ? '健康且未冷却，可被调度选中' : 'API 服务未运行，无实时池状态'}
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
          hint="已选入 CodeArts 池的账号数（codearts_enabled_uids）"
        />
      </div>

      <div className="mt-5 grid grid-cols-1 items-stretch gap-5 lg:grid-cols-2">
        {/* 账号池选择（资源级） */}
        <div className="card flex flex-col p-5">
          <div className="mb-4 flex items-center justify-between">
            <div className="flex items-center gap-2">
              <Activity size={18} className="text-brand-500" />
              <h2 className="text-sm font-semibold text-slate-800 dark:text-zinc-100">
                账号池选择
              </h2>
            </div>
            <div className="flex items-center gap-2">
              {running && (
                <button
                  className="btn-ghost flex items-center gap-1 text-xs"
                  onClick={() => setCooldownConfirm(true)}
                  disabled={clearingCooldowns}
                  title="清除所有账号的冷却状态"
                >
                  <Eraser size={13} className={clearingCooldowns ? 'animate-pulse' : ''} />
                  {clearingCooldowns ? '清除中…' : '清除冷却'}
                </button>
              )}
              <button
                className="btn-ghost flex items-center gap-1 text-xs"
                onClick={() => {
                  void loadPool(true);
                  void loadAccounts();
                }}
                disabled={refreshingPool}
                title="刷新池配置与账号运行态；模型目录刷新用下方「刷新」按钮"
              >
                <RefreshCw size={13} className={refreshingPool ? 'animate-spin' : ''} />
                {refreshingPool ? '刷新中…' : '刷新池配置'}
              </button>
              {/* 保存不随账号列表空态隐藏：删光账号后仍需保存「关闭上游/清空池配置」 */}
              <button
                className="btn-ghost flex items-center gap-1 text-xs"
                onClick={() => void savePool()}
                disabled={savingPool || reserveResetSaving}
                title="保存账号池"
              >
                <Save size={13} className={savingPool ? 'animate-pulse' : ''} />
                {savingPool ? '保存中…' : '保存'}
              </button>
            </div>
          </div>

          {accounts.length === 0 ? (
            <p className="flex-1 py-8 text-center text-sm text-slate-400">
              尚无 CodeArts 账号，请先在「账号管理」录入 AK/SK 或 OAuth 登录
            </p>
          ) : (
            <>
              {/* 分组/标签筛选（共享分组与标签，保存后热重载即时生效） */}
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
                      {(poolGroups.size > 0 || poolTags.size > 0) && (
                        <>
                          <span className="pt-0.5 text-xs text-slate-400">
                            将纳入 {poolPreview.inPool} 个账号
                            {poolPreview.excluded > 0 &&
                              `，${poolPreview.excluded} 个筛选外账号不参与调度`}
                          </span>
                          {poolPreview.inPool === 0 && (
                            <span className="pt-0.5 text-xs font-medium text-amber-600 dark:text-amber-400">
                              当前分组/标签组合展开为空集：保存后该池将无可取号账号
                            </span>
                          )}
                        </>
                      )}
                    </div>
                  </div>
                )}
                <p className="text-xs text-slate-400 dark:text-zinc-500">
                  分组筛选作用于网关取号范围，保存后即时生效；不选分组 = 全部参与。
                  池间节点链请在全局 API 管理「资源总览 → 调度策略中心」配置；池内取号策略沿用已有配置。
                </p>
                {/* 标签筛选：与分组合取交集；标签在「账号管理 → 标签管理」维护 */}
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
              </div>

              <div className="mb-3 flex items-center gap-2">
                <button
                  className="text-xs text-brand-600 hover:underline dark:text-brand-400"
                  onClick={() => setEnabledUids(new Set(accounts.map((a) => a.id)))}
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
                  已选 {enabledUids?.size ?? 0} / {accounts.length}
                </span>
              </div>

              <div className="space-y-1">
                {accounts.map((a) => {
                  const checked = enabledUids?.has(a.id) ?? false;
                  const poolItem = poolStatus.find((p) => p.uid === a.id);
                  const filteredOut = !inPoolFilter(a.id);
                  return (
                    <label
                      key={a.id}
                      className={`flex cursor-pointer items-center gap-3 rounded-lg px-3 py-2 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50 ${
                        filteredOut ? 'opacity-50' : ''
                      }`}
                    >
                      <input
                        type="checkbox"
                        className="h-4 w-4 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                        checked={checked}
                        onChange={() => toggleUid(a.id)}
                      />
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-sm font-medium text-slate-700 dark:text-zinc-200">
                          {a.name || a.ak_masked || a.id}
                        </div>
                        <div className="truncate text-xs text-slate-400">{a.id}</div>
                      </div>
                      <div className="flex shrink-0 items-center gap-2">
                        {filteredOut && <Badge tone="slate">筛选外</Badge>}
                        {a.needs_relogin && <Badge tone="amber">需重登</Badge>}
                        {a.has_credential === false && <Badge tone="amber">无凭证</Badge>}
                        {(a.credits_balance ?? 0) > 0 && (
                          <span className="text-xs tabular-nums text-slate-500 dark:text-zinc-400">
                            {(a.credits_balance ?? 0).toFixed(0)} 积分
                          </span>
                        )}
                        {/* 运行时健康徽标：禁用/积分耗尽/冷却原因/零积分/在途·就绪 */}
                        <PoolHealthBadges
                          s={poolItem}
                          running={running}
                          creditsFetchedAt={rfc3339ToUnixSecs(a.credits_fetched_at)}
                        />
                      </div>
                    </label>
                  );
                })}
              </div>
            </>
          )}

          {/* 资源开关与调度参数（与 Trae 页同面板，共用右上角「保存」；不随账号
              列表空态隐藏——删光账号后仍需能关闭上游/清空池配置） */}
          <div className="mt-4 border-t border-slate-100 pt-3 dark:border-zinc-800">
                <div className="mb-2 flex items-center gap-2">
                  <ToggleLeft size={16} className="text-brand-500" />
                  <span className="text-sm font-medium">资源开关与调度参数</span>
                </div>
                <div className="mb-2">
                  {caEnabled ? (
                    <Badge tone="green">上游已启用</Badge>
                  ) : (
                    <Badge tone="amber">上游未启用 — CodeArts 源模型将显式报错</Badge>
                  )}
                </div>
                <div className="space-y-1.5">
                  {/* 本池开关：CodeArts 页管 codearts_enabled */}
                  <label className="flex cursor-pointer items-start gap-2.5 rounded-md px-1.5 py-1.5 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50">
                    <input
                      type="checkbox"
                      className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                      checked={caEnabled}
                      onChange={(e) => setCaEnabled(e.target.checked)}
                    />
                    <span className="min-w-0">
                      <span className="block text-xs text-slate-700 dark:text-zinc-200">启用 CodeArts 上游</span>
                      <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                        CodeArts 目录模型路由到 AK/SK 账号池，消耗各账号套餐积分；
                        关闭后仅 CodeArts 源模型显式报错，其余池不受影响
                      </span>
                    </span>
                  </label>
                  {/* 会话粘性开关（CodeArts 池显式独立开关，默认开：保上游 prompt cache） */}
                  <label className="flex cursor-pointer items-start gap-2.5 rounded-md px-1.5 py-1.5 transition hover:bg-slate-50 dark:hover:bg-zinc-800/50">
                    <input
                      type="checkbox"
                      className="mt-0.5 h-3.5 w-3.5 rounded border-slate-300 text-brand-600 focus:ring-brand-500"
                      checked={caStickyEnabled}
                      onChange={(e) => setCaStickyEnabled(e.target.checked)}
                    />
                    <span className="min-w-0">
                      <span className="block text-xs text-slate-700 dark:text-zinc-200">启用会话粘性</span>
                      <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                        显式 conversationId / 消息指纹在粘性 TTL 内绑定同一账号（默认开，保上游 prompt cache）
                      </span>
                    </span>
                  </label>
                </div>
                {/* 调度参数（CodeArts 池专属）：数值热参数，保存即热生效 */}
                <div className="mt-4">
                  <div className="mb-2 flex items-center gap-2">
                    <Gauge size={15} className="text-brand-500" />
                    <span className="text-sm font-medium">调度参数</span>
                    <span className="text-xs text-slate-400">CodeArts 池专属 · 保存即热生效</span>
                  </div>
                  <div className="space-y-3 rounded-lg bg-slate-50 p-3 dark:bg-zinc-800/50">
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          账号并发上限（码道每账号名额为 3）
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
                          value={caConcurrency}
                          onChange={(e) =>
                            setCaConcurrency(Math.max(0, Math.min(32, Number(e.target.value) || 0)))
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
                          value={caPoolStickyTtl}
                          onChange={(e) =>
                            setCaPoolStickyTtl(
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
                          显式 conversationId / 消息指纹绑定账号的有效期
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={0}
                          max={86400}
                          step={60}
                          value={caStickyTtl}
                          onChange={(e) =>
                            setCaStickyTtl(Math.max(0, Math.min(86400, Number(e.target.value) || 0)))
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
                          value={caHedgeMs}
                          onChange={(e) =>
                            setCaHedgeMs(Math.max(0, Math.min(8000, Number(e.target.value) || 0)))
                          }
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">ms</span>
                      </span>
                    </div>
                    {/* 账号保留剩余积分（issue #91 per-pool 化）：null = 跟随全局，随面板「保存」一并提交 */}
                    <div className="flex items-center justify-between gap-3">
                      <span className="min-w-0">
                        <span className="block text-xs text-slate-700 dark:text-zinc-200">
                          账号保留剩余积分
                        </span>
                        <span className="block text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
                          剩余积分低于或等于该值的账号暂停参与 CodeArts 池调度；0 = 关闭
                          {caReserveCredits === null && reserveCreditsGlobal !== null
                            ? `（未单独设置，当前跟随全局 ${reserveCreditsGlobal}）`
                            : ''}
                        </span>
                      </span>
                      <span className="flex shrink-0 items-center gap-1.5">
                        <input
                          type="number"
                          min={0}
                          step={1}
                          value={caReserveCredits ?? reserveCreditsGlobal ?? 50}
                          onChange={(e) =>
                            // 清空 = 回置「跟随全局」而非误落 0（0 = 关闭本池过滤）；统一取整
                            setCaReserveCredits(
                              e.target.value === '' ? null : Math.max(0, Math.round(Number(e.target.value) || 0)),
                            )
                          }
                          className="w-24 rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-right text-xs tabular-nums text-slate-700 focus:border-brand-400 focus:outline-none dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
                        />
                        <span className="text-[11px] text-slate-400">积分</span>
                        {caReserveCredits !== null && (
                          <button
                            type="button"
                            className="text-[11px] text-slate-400 hover:text-brand-500 disabled:cursor-not-allowed disabled:opacity-50"
                            title="立即清除本池显式值，恢复跟随全局默认（无需点保存）"
                            // 并发禁用（docker 批审查修复）：与 in-flight 保存/清除并发时
                            // 旧显式值可覆盖刚落库的值；resetSaving 置位期间禁点
                            disabled={reserveResetSaving || savingPool}
                            onClick={() => {
                              setReserveResetSaving(true);
                              void (async () => {
                                try {
                                  const g = await api.apiServer.poolReserveReset('codearts');
                                  setCaReserveCredits(null);
                                  loadedCaReserveRef.current = null;
                                  setReserveCreditsGlobal(g);
                                  toast('success', `CodeArts 池保留积分已恢复跟随全局（当前全局 ${g}）`);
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
                  </div>
                </div>
                <p className="mt-3 text-xs text-slate-400 dark:text-zinc-500">
                  上方勾选与分组筛选决定 CodeArts 池取号范围（保存后即时生效）；
                  池间节点链在全局 API 管理「调度策略中心」配置；池内取号策略沿用已有配置。
                </p>
          </div>
        </div>

        {/* 模型目录（CodeArts）：统一目录聚合 codearts 源 + L1 人工元数据编辑 */}
        <div className="card flex flex-col p-5">
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Layers size={18} className="text-brand-500" />
              <h2 className="text-sm font-semibold text-slate-800 dark:text-zinc-100">
                模型目录（CodeArts）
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
                {syncingModels ? '同步中…' : '同步码道模型'}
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
            模型目录来自码道网关 <code className="font-mono">/v1/model/builtin</code> 每日同步；
            名称带 <span className="font-bold text-amber-500">*</span> 表示已人工维护（同步不覆盖）。
          </p>

          {/* 定时同步（app Settings）：应用内置调度器每日到点自动执行，无账号时静默跳过 */}
          <div className="mb-3 flex flex-wrap items-center gap-2 rounded-lg border border-slate-200 p-2.5 text-xs dark:border-zinc-800">
            <label className="flex cursor-pointer items-center gap-1.5">
              <input
                type="checkbox"
                checked={modelsSyncCfg.enabled}
                onChange={(e) => setModelsSyncCfg((f) => ({ ...f, enabled: e.target.checked }))}
              />
              每日定时同步
            </label>
            <input
              type="time"
              value={modelsSyncCfg.hhmm}
              onChange={(e) => setModelsSyncCfg((f) => ({ ...f, hhmm: e.target.value || '05:58' }))}
              disabled={!modelsSyncCfg.enabled}
              className="input h-8 !w-28 text-xs"
            />
            <button
              className="btn-outline !px-2 !py-1"
              disabled={savingModelsSyncCfg}
              onClick={() => void saveModelsSyncCfg()}
            >
              {savingModelsSyncCfg ? <Spinner /> : <Save size={13} />} 保存
            </button>
            <span className="text-slate-400 dark:text-zinc-500">
              {modelsSyncCfg.enabled
                ? `应用运行期间每天 ${modelsSyncCfg.hhmm || '05:58'} 自动同步（无账号时静默跳过）`
                : '已关闭定时同步，仅手动同步'}
            </span>
          </div>

          {models.length === 0 ? (
            <div className="flex-1 py-8 text-center text-sm text-slate-400">
              <p>暂无模型数据 — 点击「同步码道模型」拉取码道官方模型清单</p>
              <p className="mt-1.5 text-xs">
                同步依赖已录入凭证的 CodeArts 账号：请先在「账号管理」完成账号登录（OAuth 凭据自动录入）
              </p>
            </div>
          ) : (
            <div className="flex-1 overflow-x-auto">
              <table className="w-full text-sm">
                <thead>
                  <tr className="border-b border-slate-200 text-left text-xs text-slate-500 dark:border-zinc-700 dark:text-zinc-400">
                    <th className="pb-2 pr-3 font-medium">模型 ID</th>
                    <th className="pb-2 pr-3 font-medium">展示名</th>
                    <th className="pb-2 pr-3 font-medium">厂商</th>
                    <th className="pb-2 pr-3 text-right font-medium">倍率</th>
                    <th className="pb-2 pr-3 font-medium">思考强度</th>
                    <th className="pb-2 pr-3 text-right font-medium">上下文</th>
                    <th className="pb-2 pr-3 text-center font-medium">图片</th>
                    <th className="pb-2 text-right font-medium">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {models.map((m) => {
                    const caDisabled =
                      m.sources.find((s) => s.pool === 'codearts')?.disabled === true;
                    return (
                      <tr
                        key={m.id}
                        className="border-b border-slate-100 last:border-0 dark:border-zinc-800"
                      >
                        <td className="py-2 pr-3 font-mono text-xs font-medium text-slate-700 dark:text-zinc-200">
                          {m.id}
                          {caDisabled && (
                            <sup
                              className="ml-0.5 font-sans text-[9px] font-bold leading-none text-slate-400 dark:text-zinc-500"
                              title="L1 已禁用：请求不再路由 CodeArts 源（可在编辑弹框重新启用）"
                            >
                              已禁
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
                        {/* 厂商列：条目标注优先，未命中显示 — */}
                        <td className="py-2 pr-3 text-xs text-slate-500 dark:text-zinc-400">
                          {m.vendor || '—'}
                        </td>
                        <td className="py-2 pr-3 text-right tabular-nums text-amber-600 dark:text-amber-400">
                          {m.rate != null ? m.rate.toFixed(2) : '—'}
                        </td>
                        <td className="py-2 pr-3 text-xs text-slate-500 dark:text-zinc-400">
                          {m.efforts.length > 0 ? m.efforts.join(' / ') : '—'}
                        </td>
                        <td className="py-2 pr-3 text-right tabular-nums text-xs text-slate-500 dark:text-zinc-400">
                          {m.context_length != null ? `${Math.round(m.context_length / 1000)}k` : '—'}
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
                            className="btn-ghost !p-2"
                            title="编辑模型元数据"
                            onClick={() => void openEdit(m)}
                          >
                            <Pencil size={14} />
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

      {/* 模型元数据编辑弹框（L1 覆盖层）：字段全部可留空 = 交由目录同步值兜底 */}
      <Modal
        open={editing !== null}
        onClose={() => {
          // 确认弹框叠开时 Esc 仅关确认层；保存/清除进行中屏蔽 Esc/背景/X 关闭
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
                title="清除 L1 人工覆盖，恢复目录同步值"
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
          人工维护为最高优先级（L1），目录同步不覆盖；<b>留空 = 未设置</b>，交由目录同步值兜底。
        </p>
        <div className="grid grid-cols-2 gap-3">
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">展示名</label>
            <input
              className={metaInputCls}
              value={fLabel}
              onChange={(e) => setFLabel(e.target.value)}
              placeholder="留空 = 目录同步值"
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
              placeholder="留空 = 目录同步值（如 0.7）"
              disabled={loadingMeta}
            />
          </div>
          <div className="col-span-2">
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">
              思考强度档位（可多选；全不选 = 未设置）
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
          </div>
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">
              上下文长度（目录声明）
            </label>
            <input
              className={metaInputCls}
              type="number"
              step="1"
              min="0"
              value={fContext}
              onChange={(e) => setFContext(e.target.value)}
              placeholder="如 128000"
              disabled={loadingMeta}
            />
            <p className="mt-1 text-[11px] leading-4 text-slate-400 dark:text-zinc-500">
              只影响展示，不改变实际请求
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
              <option value="">未设置（目录同步值）</option>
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
              <option value="false">禁用（不路由 CodeArts 源）</option>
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
            此操作作用于<b>全部平台的账号池</b>（Trae / Qoder / CodeArts / Buddy 等），不止当前 CodeArts 页——
            清除后所有池中冷却中的账号将立即重新参与调度（若故障未恢复可能再次失败冷却）。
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
            清除后恢复目录同步值，人工值不可恢复。
          </div>
        </div>
      </Modal>
    </div>
  );
}
