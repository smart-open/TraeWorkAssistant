/** 豆包续期巡检状态中文映射（共享常量，2026-12 审查 nit：DoubaoSettings 与
 *  DoubaoAccounts 双份维护收敛到此处，此前直接透出英文枚举 ok/expired/…） */
export const RENEW_STATUS_LABEL: Record<string, string> = {
  ok: '有效',
  expired: '已过期',
  error: '异常',
  unknown: '未探活',
};
