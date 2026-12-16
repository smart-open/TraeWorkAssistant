/**
 * 豆包续期巡检状态中文映射（共享口径：原在 DoubaoSettings.tsx 与
 * DoubaoAccounts.tsx 双份维护，新增状态易漏改一处）。
 * 值域与后端 tasks/doubao_session.rs 的 api_probe 产出枚举对齐
 *（ok / expired / error，无凭证槽位探针补 unknown），缺键兜底透出原文。
 */
export const DOUBAO_RENEW_STATUS_LABELS: Record<string, string> = {
  ok: '有效',
  expired: '已过期',
  error: '异常',
  unknown: '未探活',
};
