/**
 * 资源总览（ResourceSummary）多池摘要指标的纯计算，抽出以便单测。
 * 池内成员口径（与后端 apply_pool_snapshot 装配语义一致）：
 * - Trae：enabled_uids（按 AccountView.user_id 匹配）∩ 分组筛选（group_ids）
 *   ∩ 标签筛选（trae_tag_ids）——对齐后端 apply_pool_snapshot 装配语义
 *   （先按 trae_tag_ids 过滤再 sync_from_accounts 做 enabled_uids ∩ group_ids
 *   交集；分组筛选激活时未分组账号不入池）；
 * - Buddy：分组筛选（wb_group_ids）∩ 标签筛选（wb_tag_ids）→ 白名单
 *   （wb_enabled_uids 非空按名单取，空/缺失 = fail-open 全部含凭证账号入池）；
 * - Qoder：分组筛选（qoder_group_ids）∩ 标签筛选（qoder_tag_ids）→ 白名单
 *   （qoder_enabled_uids 非空按名单取，空/缺失 = fail-open 全部含凭证账号入池）；
 * - BuddyAI 国际：分组筛选（buddy_ai_group_ids）∩ 标签筛选（buddy_ai_tag_ids）；
 *   无独立白名单字段 = fail-open 全部含凭证账号入池（已停用账号不入池，与后端一致）。
 * - CodeArts：分组筛选（codearts_group_ids）∩ 标签筛选（codearts_tag_ids）→ 白名单
 *   （codearts_enabled_uids 非空按名单取，空/缺失 = fail-open 全部含凭证账号入池）；
 *   与 Qoder 同口径。
 * - DuMate：启用且凭证存在的账号入池（与后端 sync_from_dumate 一致）；无积分/倍率。
 * 积分口径：可用积分 = 池内账号积分之和；积分总余额 = 全部账号积分之和；
 * Buddy/Qoder/BuddyAI/CodeArts 侧全部账号无余额数据（credits_balance 全 null）时返回 null
 * （上层展示「未知」）。
 */
import type {
  AccountView,
  ApiPoolFile,
  BuddyAiAccountView,
  CodeartsAccountView,
  DuMateAccountView,
  CustomModel,
  QoderAccountView,
  TagView,
  WorkBuddyAccountView,
} from '../../types';

/** 单个池的账号快照健康；只表达本地已加载快照，不是实时调度探测。 */
export interface PoolHealthSnapshot {
  /** 池内账号数（含凭证/白名单/分组/标签过滤后） */
  pooled: number;
  /** 账号状态健康数（不含禁用/需重登/冷却） */
  healthy: number;
  /** 当前快照下可调度账号数（积分规则可判定且通过） */
  available: number;
  /** 积分快照缺失或已陈旧，无法判定可用性的健康账号数 */
  unknown: number;
  /** 积分维度被排除的健康账号数（零积分 / 过期 / 新鲜快照低于保留阈值） */
  creditBlocked: number;
  /** 其中明确由新鲜快照 credit_reserve 排除的账号数 */
  reserveBlocked: number;
  /** 账号级状态不可用数（禁用 / 需重登 / 冷却） */
  unavailable: number;
}

export interface PoolMetrics {
  /** Trae 池内账号数（enabled_uids ∩ 分组 ∩ 标签，对齐后端装配语义） */
  traePoolCount: number;
  /** Trae 池内账号通用积分之和 */
  traePoolCredits: number;
  /** Trae 账号总数 */
  traeAccountTotal: number;
  /** Trae 全部账号通用积分之和 */
  traeTotalCredits: number;
  /** Buddy 上游开关 */
  buddyEnabled: boolean;
  /** Buddy 池内账号数（分组 ∩ 标签 → 白名单，白名单空 = fail-open） */
  buddyPoolCount: number;
  /** Buddy 池内账号积分之和；无任何余额数据 = null（展示「未知」） */
  buddyPoolCredits: number | null;
  /** Buddy 全部含凭证账号积分之和；无任何余额数据 = null */
  buddyTotalCredits: number | null;
  /** Buddy 账号总数 */
  buddyAccountTotal: number;
  /** BuddyAI 国际池上游开关 */
  buddyAiEnabled: boolean;
  /** BuddyAI 国际池内账号数（分组 ∩ 标签筛选，空 = fail-open 全部含凭证账号） */
  buddyAiPoolCount: number;
  /** BuddyAI 国际池内账号积分之和；无任何余额数据 = null（展示「未知」） */
  buddyAiPoolCredits: number | null;
  /** BuddyAI 国际全部含凭证账号积分之和；无任何余额数据 = null */
  buddyAiTotalCredits: number | null;
  /** BuddyAI 国际账号总数 */
  buddyAiAccountTotal: number;
  /** Qoder 上游开关 */
  qoderEnabled: boolean;
  /** Qoder 池内账号数（分组 ∩ 标签 → 白名单，白名单空 = fail-open） */
  qoderPoolCount: number;
  /** Qoder 池内账号积分之和；无任何余额数据 = null（展示「未知」） */
  qoderPoolCredits: number | null;
  /** Qoder 全部含凭证账号积分之和；无任何余额数据 = null */
  qoderTotalCredits: number | null;
  /** Qoder 账号总数 */
  qoderAccountTotal: number;
  /** CodeArts 上游开关（华为云码道） */
  codeartsEnabled: boolean;
  /** CodeArts 池内账号数（分组 ∩ 标签 → 白名单，白名单空 = fail-open） */
  codeartsPoolCount: number;
  /** CodeArts 池内账号积分之和；无任何余额数据 = null（展示「未知」） */
  codeartsPoolCredits: number | null;
  /** CodeArts 全部含凭证账号积分之和；无任何余额数据 = null */
  codeartsTotalCredits: number | null;
  /** CodeArts 账号总数 */
  codeartsAccountTotal: number;
  /** DuMate 上游开关（默认关） */
  dumateEnabled: boolean;
  /** DuMate 池内账号数（启用且凭证存在；与后端 sync_from_dumate 同口径） */
  dumatePoolCount: number;
  /** DuMate 账号总数（含凭证缺失与停用） */
  dumateAccountTotal: number;
  /** 自定义模型池：启用条目数 */
  customEnabledCount: number;
  /** 自定义模型池：总条目数 */
  customModelTotal: number;
  /** 各内置池账号快照健康（节点状态展示；不新增后端 API） */
  dispatchHealth: {
    trae: PoolHealthSnapshot;
    buddy: PoolHealthSnapshot;
    buddyAi: PoolHealthSnapshot;
    qoder: PoolHealthSnapshot;
    codearts: PoolHealthSnapshot;
    dumate: PoolHealthSnapshot;
  };
}

interface HealthAccount {
  healthy: boolean;
  credits: number | null;
  fetchedAt: string | null;
  expiresAt: number | null;
}

/** 与后端 RESERVE_STALE_SECS 对齐：超过 24h 的积分快照不再用于 credit_reserve 归因。 */
const RESERVE_STALE_MS = 24 * 3600 * 1000;

/** 账号快照健康归类；只做本地可判定部分，实时冷却/模型冷却由后端负责。 */
function summarizeHealth(accounts: HealthAccount[], reserve: number, nowMs: number): PoolHealthSnapshot {
  let healthy = 0;
  let available = 0;
  let unknown = 0;
  let zero = 0;
  let expired = 0;
  let reserveBlocked = 0;
  let unavailable = 0;
  for (const account of accounts) {
    if (!account.healthy) { unavailable += 1; continue; }
    healthy += 1;
    if (account.expiresAt != null && account.expiresAt > 0 && account.expiresAt * 1000 < nowMs) {
      expired += 1;
      continue;
    }
    if (account.credits == null) { unknown += 1; continue; }
    if (account.credits <= 0) { zero += 1; continue; }
    const fetched = account.fetchedAt ? Date.parse(account.fetchedAt) : Number.NaN;
    const fresh = Number.isFinite(fetched) && fetched <= nowMs && nowMs - fetched <= RESERVE_STALE_MS;
    if (reserve > 0) {
      if (fresh && account.credits <= reserve) { reserveBlocked += 1; continue; }
      if (!fresh) { unknown += 1; continue; }
    }
    available += 1;
  }
  return {
    pooled: accounts.length,
    healthy,
    available,
    unknown,
    creditBlocked: zero + expired + reserveBlocked,
    reserveBlocked,
    unavailable,
  };
}

/** 选中标签的账号 uid 并集；null = 未选标签（不限，fail-open） */
function tagUidUnion(tagIds: string[], tags: TagView[]): Set<string> | null {
  if (tagIds.length === 0) return null;
  const s = new Set<string>();
  for (const t of tags) {
    if (!tagIds.includes(t.id)) continue;
    for (const u of t.uids ?? []) s.add(u);
  }
  return s;
}

/** 分组 ∩ 标签双维过滤（tagSet null = 不限标签；groupId 为空串 = 未分组账号） */
function inOrgScope(
  groupId: string,
  groupIds: string[],
  uid: string,
  tagSet: Set<string> | null,
): boolean {
  const groupOk = groupIds.length === 0 || groupIds.includes(groupId);
  const tagOk = tagSet == null || tagSet.has(uid);
  return groupOk && tagOk;
}

export function computePoolMetrics(
  pool: ApiPoolFile | null,
  accounts: AccountView[],
  wbAccounts: WorkBuddyAccountView[],
  customModels: CustomModel[],
  qoderAccounts: QoderAccountView[] = [],
  buddyAiAccounts: BuddyAiAccountView[] = [],
  tags: TagView[] = [],
  codeartsAccounts: CodeartsAccountView[] = [],
  dumateAccounts: DuMateAccountView[] = [],
  reserveCredits = 0,
  nowMs = Date.now(),
): PoolMetrics {
  // Trae 池内口径：enabled_uids ∩ 分组（group_ids）∩ 标签（trae_tag_ids）。
  // 此前仅按 enabled_uids 过滤，被分组/标签拦截的账号被计入池内，使
  // ResourceSummary「未入池账号」差额漏报（审查修复，issue #186 排障目标）。
  // group_id null（未分组）按空串比对：分组筛选激活时未分组账号不入池，
  // 与后端 membership.get(uid).map_or(false, ...) 语义一致
  const traePoolUids = pool?.enabled_uids ?? [];
  const traeGroupIds = pool?.group_ids ?? [];
  const traeTagSet = tagUidUnion(pool?.trae_tag_ids ?? [], tags);
  const traePoolAccounts = accounts
    .filter((a) => traePoolUids.includes(a.user_id))
    .filter((a) => inOrgScope(a.group_id ?? '', traeGroupIds, a.user_id, traeTagSet));

  // Buddy 池内口径：分组 ∩ 标签过滤后，白名单非空按名单取（fail-open 冻结语义：
  // 显式名单优先；空/缺失 = 过滤后全集自动入池）
  const credAccounts = wbAccounts.filter((a) => a.has_credential);
  const wbGroupIds = pool?.wb_group_ids ?? [];
  const wbTagSet = tagUidUnion(pool?.wb_tag_ids ?? [], tags);
  const wbOrgScoped = credAccounts.filter((a) => inOrgScope(a.group_id, wbGroupIds, a.id, wbTagSet));
  const wbPoolIds = pool?.wb_enabled_uids ?? [];
  const buddyPoolAccounts = wbPoolIds.length ? wbOrgScoped.filter((a) => wbPoolIds.includes(a.id)) : wbOrgScoped;
  const buddyPoolKnown = buddyPoolAccounts.some((a) => a.credits_balance != null);
  const buddyTotalKnown = credAccounts.some((a) => a.credits_balance != null);

  // Qoder 池内口径：分组 ∩ 标签 → 白名单（qoder_enabled_uids 非空按名单取，
  // 空/缺失 = fail-open 全部含凭证账号入池）
  const qoderCredAccounts = qoderAccounts.filter((a) => a.has_credential);
  const qoderGroupIds = pool?.qoder_group_ids ?? [];
  const qoderTagSet = tagUidUnion(pool?.qoder_tag_ids ?? [], tags);
  const qoderOrgScoped = qoderCredAccounts.filter((a) =>
    inOrgScope(a.group_id, qoderGroupIds, a.id, qoderTagSet),
  );
  const qoderPoolIds = pool?.qoder_enabled_uids ?? [];
  const qoderPoolAccounts = qoderPoolIds.length
    ? qoderOrgScoped.filter((a) => qoderPoolIds.includes(a.id))
    : qoderOrgScoped;
  const qoderKnown = qoderPoolAccounts.some((a) => a.credits_balance != null);
  const qoderTotalKnown = qoderCredAccounts.some((a) => a.credits_balance != null);

  // CodeArts 池内口径：分组 ∩ 标签 → 白名单（codearts_enabled_uids 非空按名单取，
  // 空/缺失 = fail-open 全部含凭证账号入池），与 Qoder 同口径
  const codeartsCredAccounts = codeartsAccounts.filter((a) => a.has_credential);
  const codeartsGroupIds = pool?.codearts_group_ids ?? [];
  const codeartsTagSet = tagUidUnion(pool?.codearts_tag_ids ?? [], tags);
  const codeartsOrgScoped = codeartsCredAccounts.filter((a) =>
    inOrgScope(a.group_id ?? '', codeartsGroupIds, a.id, codeartsTagSet),
  );
  const codeartsPoolIds = pool?.codearts_enabled_uids ?? [];
  const codeartsPoolAccounts = codeartsPoolIds.length
    ? codeartsOrgScoped.filter((a) => codeartsPoolIds.includes(a.id))
    : codeartsOrgScoped;
  const codeartsKnown = codeartsPoolAccounts.some((a) => a.credits_balance != null);
  const codeartsTotalKnown = codeartsCredAccounts.some((a) => a.credits_balance != null);

  // BuddyAI 国际池内口径：分组 ∩ 标签（无独立白名单字段 = fail-open 全部含
  // 凭证账号入池）；已停用（disabled）账号不入网关池，与后端装配一致不计入
  const buddyAiCredAccounts = buddyAiAccounts.filter((a) => !a.disabled && a.has_credential);
  const buddyAiGroupIds = pool?.buddy_ai_group_ids ?? [];
  const buddyAiTagSet = tagUidUnion(pool?.buddy_ai_tag_ids ?? [], tags);
  const buddyAiPoolAccounts = buddyAiCredAccounts.filter((a) =>
    inOrgScope(a.group_id, buddyAiGroupIds, a.id, buddyAiTagSet),
  );
  const buddyAiPoolKnown = buddyAiPoolAccounts.some((a) => a.credits_balance != null);
  const buddyAiTotalKnown = buddyAiCredAccounts.some((a) => a.credits_balance != null);

  return {
    traePoolCount: traePoolAccounts.length,
    traePoolCredits: traePoolAccounts.reduce((s, a) => s + (a.general_credits ?? 0), 0),
    traeAccountTotal: accounts.length,
    traeTotalCredits: accounts.reduce((s, a) => s + (a.general_credits ?? 0), 0),
    buddyEnabled: pool?.wb_enabled ?? false,
    buddyPoolCount: buddyPoolAccounts.length,
    buddyPoolCredits: buddyPoolKnown ? buddyPoolAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0) : null,
    buddyTotalCredits: buddyTotalKnown ? credAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0) : null,
    buddyAccountTotal: wbAccounts.length,
    buddyAiEnabled: pool?.buddy_ai_enabled ?? false,
    buddyAiPoolCount: buddyAiPoolAccounts.length,
    buddyAiPoolCredits: buddyAiPoolKnown
      ? buddyAiPoolAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0)
      : null,
    buddyAiTotalCredits: buddyAiTotalKnown
      ? buddyAiCredAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0)
      : null,
    buddyAiAccountTotal: buddyAiAccounts.length,
    qoderEnabled: pool?.qoder_enabled ?? false,
    qoderPoolCount: qoderPoolAccounts.length,
    qoderPoolCredits: qoderKnown ? qoderPoolAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0) : null,
    qoderTotalCredits: qoderTotalKnown ? qoderCredAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0) : null,
    qoderAccountTotal: qoderAccounts.length,
    codeartsEnabled: pool?.codearts_enabled ?? false,
    codeartsPoolCount: codeartsPoolAccounts.length,
    codeartsPoolCredits: codeartsKnown
      ? codeartsPoolAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0)
      : null,
    codeartsTotalCredits: codeartsTotalKnown
      ? codeartsCredAccounts.reduce((s, a) => s + (a.credits_balance ?? 0), 0)
      : null,
    codeartsAccountTotal: codeartsAccounts.length,
    dumateEnabled: pool?.dumate_enabled ?? false,
    dumatePoolCount: dumateAccounts.filter((a) => a.enabled && a.has_credential).length,
    dumateAccountTotal: dumateAccounts.length,
    customEnabledCount: customModels.filter((m) => m.enabled).length,
    customModelTotal: customModels.length,
    dispatchHealth: {
      trae: summarizeHealth(traePoolAccounts.map((a) => ({
        healthy: !a.refresh_token_invalid && a.cooldown_type == null,
        credits: a.general_credits,
        // AccountView 暂无 Trae 积分采集时间；保留未知，避免把陈旧余额当新鲜快照。
        fetchedAt: null,
        expiresAt: a.credits_expire_at,
      })), reserveCredits, nowMs),
      buddy: summarizeHealth(buddyPoolAccounts.map((a) => ({
        healthy: !a.needs_relogin,
        credits: a.credits_balance,
        fetchedAt: a.credits_fetched_at,
        expiresAt: null,
      })), reserveCredits, nowMs),
      buddyAi: summarizeHealth(buddyAiPoolAccounts.map((a) => ({
        healthy: !a.needs_relogin,
        credits: a.credits_balance,
        fetchedAt: a.credits_fetched_at,
        expiresAt: a.credits_expire_at,
      })), reserveCredits, nowMs),
      qoder: summarizeHealth(qoderPoolAccounts.map((a) => ({
        healthy: !a.needs_relogin,
        credits: a.credits_balance,
        fetchedAt: a.credits_fetched_at,
        expiresAt: null,
      })), reserveCredits, nowMs),
      codearts: summarizeHealth(codeartsPoolAccounts.map((a) => ({
        healthy: !a.needs_relogin,
        credits: a.credits_balance ?? null,
        fetchedAt: a.credits_fetched_at ?? null,
        expiresAt: a.credits_expire_at ?? null,
      })), reserveCredits, nowMs),
      // DuMate 无积分体系：后端 selectable() 对 credits=None 直接放行、不受保留线约束，
      // 故入池账号（启用且凭证存在，同 sync_from_dumate）即可用，不走积分归类。
      dumate: (() => {
        const n = dumateAccounts.filter((a) => a.enabled && a.has_credential).length;
        return { pooled: n, healthy: n, available: n, unknown: 0, creditBlocked: 0, reserveBlocked: 0, unavailable: 0 };
      })(),
    },
  };
}
