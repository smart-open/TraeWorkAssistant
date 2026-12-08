import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Clock, ListChecks, RotateCcw, Save, ShieldAlert, SlidersHorizontal } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import SchedulerTasksCard from '../../components/SchedulerTasksCard';
import { withMinDelay } from '../../lib/delay';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import type { CodeartsSettings } from '../../types';

/**
 * codearts-settings 环境配置（布局对齐 Trae 环境配置页，docker 版裁剪）：
 * ① 左列「通用配置」= 每日定时签到 + Token 定时续期 + 官方数据同步 + 诊断落盘
 * ② 右列「定时任务」（SchedulerTasksCard 统一配置 codearts-checkin / codearts-refresh /
 *   codearts-usage-sync / codearts-catalog-sync，服务端内置调度器自动执行）。
 * 交互对齐：dirty 追踪 +「撤销更改」+ 底部悬浮保存条 + 未保存角标。
 * 注：Windows 计划任务（schtasks）兜底注册/卸载为 OS 专属，docker 版不含——
 * 签到时刻与启停请在右侧定时任务卡调整。
 */
const isValidHHMM = (s: string) => /^([01]\d|2[0-3]):[0-5]\d$/.test(s.trim());

export default function CodeArtsSettings() {
  const pushToast = useAppStore((s) => s.pushToast);
  const [codeartsSettings, setCodeartsSettings] = useState<CodeartsSettings | null>(null);
  const [savedSnap, setSavedSnap] = useState<CodeartsSettings | null>(null);
  const [settingsErr, setSettingsErr] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [saving, setSaving] = useState(false);

  // dirty 追踪（对齐 Trae 环境配置）：快照对比任一字段变化即标记
  const dirty = useMemo(() => {
    if (!codeartsSettings || !savedSnap) return false;
    return (
      (codeartsSettings.auto_checkin ?? true) !== (savedSnap.auto_checkin ?? true) ||
      (codeartsSettings.checkin_hhmm ?? '') !== (savedSnap.checkin_hhmm ?? '') ||
      (codeartsSettings.token_renew_enabled ?? true) !== (savedSnap.token_renew_enabled ?? true) ||
      (codeartsSettings.token_renew_interval_hours ?? 1) !== (savedSnap.token_renew_interval_hours ?? 1) ||
      (codeartsSettings.usage_sync_mode ?? 'daily') !== (savedSnap.usage_sync_mode ?? 'daily') ||
      (codeartsSettings.usage_sync_hhmm ?? '') !== (savedSnap.usage_sync_hhmm ?? '') ||
      (codeartsSettings.diag_enabled ?? false) !== (savedSnap.diag_enabled ?? false) ||
      // 审查修复：漏比较会致只切随机签到时 dirty 恒 false、保存按钮禁用（静默丢开关）
      (codeartsSettings.checkin_random ?? false) !== (savedSnap.checkin_random ?? false)
    );
  }, [codeartsSettings, savedSnap]);

  const loadSettings = useCallback(async () => {
    try {
      const s = await api.codearts.settingsGet();
      setCodeartsSettings(s);
      setSavedSnap(s);
      setSettingsErr(false);
    } catch {
      setCodeartsSettings(null);
      setSavedSnap(null);
      setSettingsErr(true);
    }
  }, []);

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      await loadSettings();
    } catch (err) {
      pushToast('error', `检测失败：${String(err)}`);
    } finally {
      setRefreshing(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loadSettings]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const reset = () => setCodeartsSettings(savedSnap);

  const save = async () => {
    if (settingsErr || !codeartsSettings) {
      pushToast('error', '配置未加载完成，暂不可保存；请点击右上角「刷新」重新加载后重试');
      return;
    }
    if (!isValidHHMM(codeartsSettings.checkin_hhmm ?? '')) {
      pushToast('error', `签到时刻格式无效：${codeartsSettings.checkin_hhmm}（应为 HH:MM）`);
      return;
    }
    // hhmm 校验仅对 daily 生效：hourly/every_hours 不消费该时刻字段，
    // off 无同步——此前对非 off 全部校验，选 hourly 时被无关的 hhmm 挡住保存
    //（2026-12-01 移植 main 98d6c44f）
    if (codeartsSettings.usage_sync_mode === 'daily' && !isValidHHMM(codeartsSettings.usage_sync_hhmm ?? '')) {
      pushToast('error', `同步时刻格式无效：${codeartsSettings.usage_sync_hhmm}（应为 HH:MM）`);
      return;
    }
    setSaving(true);
    try {
      await withMinDelay(api.codearts.settingsSet(codeartsSettings), 500);
      pushToast('success', '配置已保存');
      await refresh();
    } catch (err) {
      pushToast('error', `保存失败：${String(err)}`);
    } finally {
      setSaving(false);
    }
  };

  const hhmm = codeartsSettings?.checkin_hhmm ?? '10:15';
  const renewHours = codeartsSettings?.token_renew_interval_hours ?? 1;
  const usageMode = codeartsSettings?.usage_sync_mode ?? 'daily';
  const usageHhmm = codeartsSettings?.usage_sync_hhmm ?? '23:50';
  // 定时任务卡 codearts-usage-sync 开关与左列「官方数据同步」模式联动（审查 M3）：
  // 后端该任务 enabled 是合成值（usage_sync_mode != "off"，scheduler.rs extra_enabled），
  // 卡内只看 disabled_tasks 会口径不一——经 overrides 绑定到 usage_sync_mode；
  // 关闭记忆最近非 off 档位，重开回落原档（默认 daily）
  const lastUsageModeRef = useRef('daily');
  useEffect(() => {
    if (usageMode !== 'off') lastUsageModeRef.current = usageMode;
  }, [usageMode]);

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="CodeArts · 环境配置"
        desc="签到行为、Token 续期、官方数据同步与诊断落盘 · 定时任务（服务端内置调度器自动执行）"
        actions={
          dirty ? (
            <div className="flex items-center gap-2">
              <span className="text-xs text-amber-500">有未保存的更改</span>
              <button onClick={reset} className="btn-outline">
                <RotateCcw size={15} /> 撤销
              </button>
              <button onClick={() => void save()} disabled={saving} className="btn-primary">
                <Save size={15} /> {saving ? '保存中…' : '保存'}
              </button>
            </div>
          ) : (
            <button
              onClick={() => void save()}
              disabled={saving || !dirty}
              className="btn-outline opacity-50"
            >
              <Save size={15} /> 已保存
            </button>
          )
        }
      />

      {/* 合规提示 */}
      <div className="mb-4 flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 p-3 text-xs text-amber-700 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-300">
        <ShieldAlert size={15} className="mt-0.5 shrink-0" />
        <span>
          合规提示：请通过华为云码道官方渠道录入 AK/SK，并自行评估自动化签到相关的条款风险。
          SK 仅在录入时提交一次、加密落库，前端不回显。
        </span>
      </div>

      <div className="grid items-start gap-4 md:grid-cols-2">
        {/* 左列：通用配置（每日定时签到 + Token 续期 + 官方数据同步 + 诊断落盘） */}
        <section className="card p-4">
          <div className="mb-3 flex items-center gap-2">
            <SlidersHorizontal size={16} className="text-violet-500" />
            <h2 className="font-medium">通用配置</h2>
          </div>

          {/* 每日定时签到（docker 版：无 Windows 计划任务兜底，启停/时刻在右侧定时任务卡调整） */}
          <h3 className="mb-1 font-medium">每日定时签到</h3>
          <p className="mb-3 text-xs text-slate-400">
            服务端内置调度器每日到点自动签到，触发时刻随底部「保存」生效；
            签到时刻与启停也可在右侧「定时任务」卡调整（codearts-checkin）。
          </p>
          <div className="space-y-3 text-sm">
            <label className="flex items-start gap-2">
              <input
                type="checkbox"
                className="mt-0.5"
                disabled={settingsErr}
                checked={codeartsSettings?.auto_checkin ?? true}
                onChange={(e) =>
                  setCodeartsSettings((s) => (s ? { ...s, auto_checkin: e.target.checked } : s))
                }
              />
              <span>
                自动签到（默认开）
                {settingsErr && (
                  <span className="mt-1 block text-xs text-amber-600 dark:text-amber-400">
                    配置加载失败，当前显示为默认值且不可修改。
                    <button
                      className="ml-1 underline hover:opacity-80 disabled:opacity-50"
                      disabled={refreshing}
                      onClick={() => void refresh()}
                    >
                      {refreshing ? '加载中…' : '重试'}
                    </button>
                  </span>
                )}
              </span>
            </label>
            <div className="flex flex-wrap items-center gap-2">
              <label className="label !mb-0">每日触发时刻</label>
              <div className="relative flex items-center">
                <Clock size={15} className="pointer-events-none absolute left-2.5 text-slate-400" />
                <input
                  type="time"
                  className="input h-9 !w-32 pl-8 text-sm"
                  disabled={
                    settingsErr ||
                    codeartsSettings?.checkin_random === true ||
                    codeartsSettings?.auto_checkin === false
                  }
                  title={
                    codeartsSettings?.checkin_random === true
                      ? '已启用随机签到，签到时刻由系统随机规划'
                      : codeartsSettings?.auto_checkin === false
                        ? '签到已停用，启用后可编辑'
                        : undefined
                  }
                  aria-label="CodeArts 签到时刻"
                  value={codeartsSettings?.checkin_hhmm ?? '10:15'}
                  onChange={(e) =>
                    setCodeartsSettings((s) =>
                      s ? { ...s, checkin_hhmm: e.target.value || '10:15' } : s,
                    )
                  }
                />
              </div>
              <label className="flex cursor-pointer items-center gap-1.5 text-sm">
                <input
                  type="checkbox"
                  disabled={settingsErr}
                  checked={codeartsSettings?.checkin_random ?? false}
                  onChange={(e) =>
                    setCodeartsSettings((s) =>
                      s ? { ...s, checkin_random: e.target.checked } : s,
                    )
                  }
                />
                随机签到
              </label>
              <span className="text-xs text-slate-400">
                {codeartsSettings?.checkin_random === true
                  ? '开启：每天为每个账号规划随机签到时刻（白天为主，账号 ≥5 固定 1 个晚间），固定时刻不生效'
                  : `每天 ${hhmm} 自动执行`}
              </span>
            </div>
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          {/* Token 定时续期：对齐 Trae「JWT Token 定时续期」块结构（标题行右侧「启用」开关） */}
          <h3 className="mb-1 flex items-center gap-1.5 font-medium">
            Token 定时续期
            <label className="ml-auto flex cursor-pointer items-center gap-1.5 text-xs font-normal text-slate-500">
              <input
                type="checkbox"
                disabled={settingsErr}
                checked={codeartsSettings?.token_renew_enabled ?? true}
                onChange={(e) =>
                  setCodeartsSettings((s) =>
                    s ? { ...s, token_renew_enabled: e.target.checked } : s,
                  )
                }
              />
              启用
            </label>
          </h3>
          <p className="mb-3 text-xs text-slate-400">
            应用运行期间按所选间隔自动兜底刷新临期 OAuth 凭证（惰性判定：凭证到期前 7 小时窗口内才真正刷新，
            轮换次数不因调度加密而增加）。无凭证的账号自动跳过；刷新失败 30 分钟后自动重试。
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <label className="label !mb-0">调度节奏</label>
            <select
              className="input h-9 !w-32 text-sm"
              disabled={settingsErr}
              value={renewHours}
              onChange={(e) =>
                setCodeartsSettings((s) =>
                  s ? { ...s, token_renew_interval_hours: Number(e.target.value) } : s,
                )
              }
            >
              <option value={1}>每 1 小时</option>
              <option value={2}>每 2 小时</option>
              <option value={3}>每 3 小时</option>
              <option value={6}>每 6 小时</option>
            </select>
            <span className="text-xs text-slate-400">
              每 {renewHours} 小时检查一次（是否真正刷新由凭证剩余时长自动判定；STS 临时凭据有效期约 2 小时，
              建议不超过 2 小时）
            </span>
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          {/* 官方数据同步：官网每日用量明细（SyncUserDailyIndicators），模式/时刻随「保存」生效 */}
          <h3 className="mb-1 font-medium">官方数据同步</h3>
          <p className="mb-3 text-xs text-slate-400">
            按所选模式拉取华为云码道官网每日用量明细（Token/缓存/会话等官方源数据，
            积分看板「官方源」Tab 与 Token 统计的数据源）；无账号时静默跳过，失败 30 分钟后自动重试。
            模式与时刻随底部「保存」生效。
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <label className="label !mb-0">同步模式</label>
            <select
              className="input h-9 !w-32 text-sm"
              disabled={settingsErr}
              value={usageMode}
              onChange={(e) =>
                setCodeartsSettings((s) => (s ? { ...s, usage_sync_mode: e.target.value } : s))
              }
            >
              <option value="daily">每日定时</option>
              <option value="every_hours">每N小时</option>
              <option value="hourly">每小时</option>
              <option value="off">关闭</option>
            </select>
            {usageMode === 'daily' && (
              <>
                <div className="relative flex items-center">
                  <Clock size={15} className="pointer-events-none absolute left-2.5 text-slate-400" />
                  <input
                    type="time"
                    className="input h-9 !w-32 pl-8 text-sm"
                    disabled={settingsErr}
                    value={usageHhmm}
                    onChange={(e) =>
                      setCodeartsSettings((s) =>
                        s ? { ...s, usage_sync_hhmm: e.target.value || '23:50' } : s,
                      )
                    }
                  />
                </div>
                <span className="text-xs text-slate-400">
                  每天 {usageHhmm} 执行
                </span>
              </>
            )}
            {usageMode === 'every_hours' && (
              <span className="text-xs text-slate-400">每 2 小时同步一次</span>
            )}
            {usageMode === 'hourly' && (
              <span className="text-xs text-slate-400">每小时同步一次</span>
            )}
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          {/* 诊断落盘 */}
          <h3 className="mb-1 font-medium">诊断落盘</h3>
          <p className="mb-3 text-xs text-slate-400">
            仅排查积分解析/模型目录/网关签名时临时开启。
          </p>
          <label className="flex items-start gap-2 text-sm">
            <input
              type="checkbox"
              className="mt-0.5"
              disabled={settingsErr}
              checked={codeartsSettings?.diag_enabled ?? false}
              onChange={(e) =>
                setCodeartsSettings((s) => (s ? { ...s, diag_enabled: e.target.checked } : s))
              }
            />
            <span>
              诊断落盘（默认关）
              <span className="block text-xs text-slate-400">
                开启后诊断任务会把上游原始响应写入 data/codearts_diag.json
                （可能含对话内容片段）；排查完成后建议关闭并删除该文件
              </span>
            </span>
          </label>
        </section>

        {/* 右列：定时任务（开关与执行时刻即时保存，含最近执行状态；推荐配置 = 全部启用 + 默认时刻） */}
        <SchedulerTasksCard
          taskKeys={['codearts-checkin', 'codearts-refresh', 'codearts-usage-sync', 'codearts-catalog-sync']}
          desc="服务端内置调度器自动执行，覆盖每日签到 / 凭证定时刷新 / 官方用量数据同步 / 模型目录同步。推荐保持全部启用。"
          overrides={{
            // 卡内只看 disabled_tasks 会与真实执行态口径漂移：后端 codearts-checkin
            // 额外受 auto_checkin、codearts-refresh 受 token_renew_enabled 门控
            // （scheduler.rs extra_enabled），左列关掉后卡内仍显示勾选（1.7.0 审查
            // 修复）——开关绑定到设置字段（表单态），随页面保存条落库
            'codearts-checkin': {
              checked: codeartsSettings?.auto_checkin ?? true,
              onToggle: (v) => setCodeartsSettings((s) => (s ? { ...s, auto_checkin: v } : s)),
            },
            'codearts-refresh': {
              checked: codeartsSettings?.token_renew_enabled ?? true,
              onToggle: (v) => setCodeartsSettings((s) => (s ? { ...s, token_renew_enabled: v } : s)),
            },
            'codearts-usage-sync': {
              checked: usageMode !== 'off',
              onToggle: (v) =>
                setCodeartsSettings((s) => (s ? { ...s, usage_sync_mode: v ? lastUsageModeRef.current : 'off' } : s)),
            },
          }}
          // 随机签到开启或签到停用时锁定 codearts-checkin 固定时刻输入（与左列
          // TaskRow disabled 同口径对齐；停用态对齐 main 审查修复：开关关 =
          // 调度器不执行该任务）
          timeLockedTitles={
            codeartsSettings?.auto_checkin === false
              ? { 'codearts-checkin': '签到已停用，启用后可编辑' }
              : codeartsSettings?.checkin_random === true
                ? { 'codearts-checkin': '随机签到已开启：按每日随机时刻执行，固定时刻不生效' }
                : undefined
          }
        />
      </div>

      {/* 底部悬浮保存条 */}
      {dirty && (
        <div className="mt-4 flex items-center justify-end gap-2 rounded-lg border border-amber-300 bg-amber-50 p-3 dark:border-amber-700 dark:bg-amber-900/20">
          <span className="text-sm text-amber-600 dark:text-amber-400">有未保存的更改</span>
          <button onClick={reset} className="btn-outline">
            <RotateCcw size={15} /> 撤销更改
          </button>
          <button onClick={() => void save()} disabled={saving} className="btn-primary">
            <Save size={15} /> {saving ? '保存中…' : '保存设置'}
          </button>
        </div>
      )}
    </div>
  );
}
