import { useCallback, useEffect, useMemo, useState } from 'react';
import { AlertTriangle, Clock, ListChecks, RotateCcw, Save, ShieldAlert, SlidersHorizontal } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import { Modal, Spinner } from '../../components/ui';
import { withMinDelay } from '../../lib/delay';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import type { CodeartsSettings } from '../../types';

/**
 * codearts-settings 环境配置（布局对齐 Trae 环境配置页）：
 * ① 左列「通用配置」= 诊断落盘
 * ② 右列「任务配置」= 签到行为（自动签到开关 + 触发时刻，含 Windows 计划任务兜底注册/卸载/状态）
 *   + Token 定时续期（codearts-refresh 按配置间隔惰性兜底刷新，标题行右侧「启用」开关）
 *   + 官方数据同步（官网每日用量明细同步，模式/时刻随底部「保存」生效）
 * 交互对齐：dirty 追踪 +「撤销更改」+ 底部悬浮保存条 + 未保存角标；卸载走 Modal 确认。
 */
const isValidHHMM = (s: string) => /^([01]\d|2[0-3]):[0-5]\d$/.test(s.trim());

export default function CodeArtsSettings() {
  const pushToast = useAppStore((s) => s.pushToast);
  const platform = useAppStore((s) => s.platform);
  const [codeartsSettings, setCodeartsSettings] = useState<CodeartsSettings | null>(null);
  const [savedSnap, setSavedSnap] = useState<CodeartsSettings | null>(null);
  const [settingsErr, setSettingsErr] = useState(false);
  const [taskTimes, setTaskTimes] = useState<string[]>([]);
  const [refreshing, setRefreshing] = useState(false);
  const [saving, setSaving] = useState(false);
  const [taskBusy, setTaskBusy] = useState(false);
  const [confirmUnregister, setConfirmUnregister] = useState(false);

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
      // mac 兼容：schtasks 状态查询仅 Windows 发起——mac 上后端恒 Err，
      // catch 静默吞掉徒增无谓 IPC（对齐 DoubaoSettings 审查修复 P2 口径）
      const ts =
        platform === 'windows'
          ? await api.codearts.checkinTaskStatus().catch(() => [] as string[])
          : [];
      setTaskTimes(ts);
      await loadSettings();
    } catch (err) {
      pushToast('error', `检测失败：${String(err)}`);
    } finally {
      setRefreshing(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loadSettings, platform]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const reset = () => setCodeartsSettings(savedSnap);

  const save = async () => {
    if (settingsErr || !codeartsSettings) {
      pushToast('error', '配置未加载完成，暂不可保存；请点击下方「重试」重新加载后重试');
      return;
    }
    if (!isValidHHMM(codeartsSettings.checkin_hhmm ?? '')) {
      pushToast('error', `签到时刻格式无效：${codeartsSettings.checkin_hhmm}（应为 HH:MM）`);
      return;
    }
    // hhmm 仅 daily 模式必填（hourly/every_hours 不使用时刻，空串合法；与后端
    // codearts_settings_set 入口校验同口径）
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

  const registerTask = async () => {
    if (taskBusy) return;
    if (platform !== 'windows') {
      pushToast('error', 'Windows 计划任务仅支持 Windows；mac 上应用内置调度器已覆盖每日签到');
      return;
    }
    if (!codeartsSettings) {
      // 配置未加载（加载失败）：真实原因是 settings 缺失，报「时刻无效」会误导
      pushToast('error', '配置未加载完成，无法注册计划任务；请先点击「重试」加载配置');
      return;
    }
    if (!isValidHHMM(codeartsSettings.checkin_hhmm ?? '')) {
      pushToast('error', `签到时刻格式无效：${codeartsSettings.checkin_hhmm}（应为 HH:MM），请先修正并保存`);
      return;
    }
    setTaskBusy(true);
    try {
      // 非空断言兜底：checkin_hhmm 理论上已过 isValidHHMM 校验，但后端返回空串时
      // trim() 后传空会给 schtasks 注册非法时刻——空值回退默认 10:15
      const hhmm = (codeartsSettings.checkin_hhmm ?? '').trim() || '10:15';
      await api.codearts.checkinTaskRegister([hhmm]);
      // 状态刷新失败单独兜底：注册已成功，若随外层 catch 误报「注册失败」会误导
      api.codearts
        .checkinTaskStatus()
        .then(setTaskTimes)
        .catch(() => {});
      // dirty 时注册的是编辑值而非已保存值：应用内调度器仍按已保存配置跑，
      // 两边时刻可能不同——明示差异避免「注册了 10:30 为什么 10:15 还在跑」困惑
      pushToast(
        'info',
        dirty
          ? `计划任务已按编辑值 ${hhmm} 注册（尚未保存）；应用内定时仍按已保存配置执行，请点击「保存」对齐`
          : `计划任务已按 ${hhmm} 注册`,
      );
    } catch (err) {
      pushToast('error', `注册失败：${String(err)}`);
    } finally {
      setTaskBusy(false);
    }
  };

  const unregisterTask = async () => {
    if (taskBusy) return;
    if (platform !== 'windows') {
      pushToast('error', 'Windows 计划任务仅支持 Windows；mac 上应用内置调度器已覆盖每日签到');
      return;
    }
    setTaskBusy(true);
    try {
      await api.codearts.checkinTaskUnregister();
      // 状态刷新失败单独兜底（同 registerTask：卸载已成功，不误报失败）
      api.codearts
        .checkinTaskStatus()
        .then(setTaskTimes)
        .catch(() => {});
      pushToast('success', 'Windows 计划任务已卸载');
    } catch (err) {
      pushToast('error', `卸载失败：${String(err)}`);
    } finally {
      setTaskBusy(false);
    }
  };

  const hhmm = codeartsSettings?.checkin_hhmm ?? '10:15';
  const renewHours = codeartsSettings?.token_renew_interval_hours ?? 1;
  const usageMode = codeartsSettings?.usage_sync_mode ?? 'daily';
  const usageHhmm = codeartsSettings?.usage_sync_hhmm ?? '23:50';

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="CodeArts · 环境配置"
        desc="签到行为、Token 续期、官方数据同步与诊断落盘"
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
        {/* 左列：通用配置（诊断落盘） */}
        <section className="card p-4">
          <div className="mb-3 flex items-center gap-2">
            <SlidersHorizontal size={16} className="text-violet-500" />
            <h2 className="font-medium">通用配置</h2>
          </div>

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
                开启后 CLI 任务 codearts-diag 会把上游原始响应写入 data/codearts_diag.json
                （可能含对话内容片段）；排查完成后建议关闭并删除该文件
              </span>
            </span>
          </label>
        </section>

        {/* 右列：任务配置（每日定时签到 + Token 定时续期 + 官方数据同步） */}
        <section className="card p-4">
          <div className="mb-3 flex items-center gap-2">
            <ListChecks size={16} className="text-violet-500" />
            <h2 className="font-medium">任务配置</h2>
          </div>

          {/* 签到行为（原左列块迁入）+ Windows 计划任务兜底合并 */}
          <h3 className="mb-1 font-medium">每日定时签到</h3>
          <p className="mb-3 text-xs text-slate-400">
            应用内置 Rust 定时调度器：应用运行期间每日到点自动签到（晚于该时刻启动会自动补跑，无需管理员权限），
            触发时刻随底部「保存」生效。
            {platform === 'windows'
              ? '下方可注册 Windows 计划任务作为兜底，注册时间复用同一时刻，在应用未启动时直接运行签到（注册/卸载需要管理员权限）。'
              : 'Windows 计划任务兜底仅支持 Windows；mac 上无需注册，应用运行期间调度器自动签到。'}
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
                  aria-label="每日触发时刻"
                  className="input h-9 !w-32 pl-8 text-sm"
                  disabled={
                    settingsErr ||
                    codeartsSettings?.checkin_random === true ||
                    codeartsSettings?.auto_checkin === false
                  }
                  title={
                    codeartsSettings?.checkin_random === true
                      ? '随机签到开启期间固定时刻不生效'
                      : codeartsSettings?.auto_checkin === false
                        ? '每日定时签到已关闭，启用后可配置触发时刻'
                        : undefined
                  }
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
                  : `每天 ${hhmm} 自动执行（应用关闭期间不执行）`}
              </span>
            </div>
            {/* Windows 计划任务兜底卡：mac 无 schtasks，整卡隐藏（对齐 DoubaoSettings 平台门控） */}
            <div
              className={`rounded-lg border border-slate-100 p-3 dark:border-zinc-800 ${
                platform !== 'windows' ? 'hidden' : ''
              }`}
            >
              <div className="mb-2 flex flex-wrap items-center gap-2">
                <Clock size={15} className="text-slate-400" />
                <span className="text-xs text-slate-500">
                  状态：{taskTimes.length > 0 ? `已注册：${taskTimes.join('、')}` : '未注册'}
                </span>
              </div>
              <p className="mb-3 text-xs text-slate-400">
                注册后应用未启动时也会到点执行签到；时刻取上方输入框当前已保存值。
              </p>
              <div className="flex flex-wrap items-center gap-2">
                {taskTimes.length > 0 ? (
                  <button
                    className="btn-danger !px-3 !py-1.5 text-xs"
                    disabled={taskBusy}
                    onClick={() => setConfirmUnregister(true)}
                  >
                    {taskBusy ? <Spinner /> : null} 卸载任务
                  </button>
                ) : (
                  <button
                    className="btn-outline !px-3 !py-1.5 text-xs"
                    disabled={taskBusy}
                    onClick={() => void registerTask()}
                  >
                    {taskBusy ? <Spinner /> : null} 注册任务
                  </button>
                )}
              </div>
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
            应用运行期间按所选模式拉取华为云码道官网每日用量明细（Token/缓存/会话等官方源数据，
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
                    aria-label="官方数据同步每日触发时刻"
                    value={usageHhmm}
                    onChange={(e) =>
                      setCodeartsSettings((s) =>
                        s ? { ...s, usage_sync_hhmm: e.target.value || '23:50' } : s,
                      )
                    }
                  />
                </div>
                <span className="text-xs text-slate-400">
                  每天 {usageHhmm} 执行（应用关闭期间不执行）
                </span>
              </>
            )}
            {usageMode === 'every_hours' && (
              <span className="text-xs text-slate-400">应用运行期间每 2 小时同步一次</span>
            )}
            {usageMode === 'hourly' && (
              <span className="text-xs text-slate-400">应用运行期间每小时同步一次</span>
            )}
          </div>
        </section>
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

      {/* 卸载确认弹框 */}
      <Modal
        open={confirmUnregister}
        onClose={() => setConfirmUnregister(false)}
        title="确认卸载定时签到任务"
        footer={
          <>
            <button className="btn-outline" onClick={() => setConfirmUnregister(false)}>
              取消
            </button>
            <button
              className="btn-danger"
              onClick={() => {
                setConfirmUnregister(false);
                void unregisterTask();
              }}
            >
              确认卸载
            </button>
          </>
        }
      >
        <div className="flex items-start gap-3">
          <AlertTriangle size={20} className="mt-0.5 shrink-0 text-amber-500" />
          <div>
            <p>
              确认卸载 Windows 定时签到计划任务
              {taskTimes.length > 0 ? `（${taskTimes.join('、')}）` : ''}？
            </p>
            <p className="mt-2 text-xs text-slate-400">
              卸载后应用未启动时将不再有签到兜底；应用内置调度不受影响，之后可随时重新注册。
            </p>
          </div>
        </div>
      </Modal>
    </div>
  );
}
