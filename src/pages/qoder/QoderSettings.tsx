import { useCallback, useEffect, useRef, useState } from 'react';
import { Save, RefreshCw, ShieldAlert, SlidersHorizontal } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import SchedulerTasksCard, { type TaskToggleOverride } from '../../components/SchedulerTasksCard';
import { Spinner } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { withMinDelay } from '../../lib/delay';
import type { QoderSettings } from '../../types';

/**
 * qoder-settings 环境配置（F-80 §5.8，布局对齐 BuddySettings，docker 版裁剪）：
 * 左列 通用配置（自动签到开关 + 随机签到开关 + 多账号签到间隔）；右列 定时任务（SchedulerTasksCard
 * 统一配置 qoder-checkin / qoder-refresh / qoder-credits-snapshot / qoder-catalog-sync /
 * qoder-sessions-compact）。qoder-checkin 开关绑定 QoderSettings.auto_checkin
 * （单源：同时门控定时签到与启动补签）；积分快照与会话流水合并由服务端内置调度器
 * 统一周期执行（scheduler_cfg），本页仅只读指引、不做本地化配置（2026-10-12 审查
 * P5：移除后端零消费的 app Settings 假面板）。桌面版的客户端路径检测 / Windows
 * 计划任务双轨为 OS 专属，docker 版不含。
 */

export default function QoderSettings() {
  const pushToast = useAppStore((s) => s.pushToast);
  const [settings, setSettings] = useState<QoderSettings | null>(null);
  const [saving, setSaving] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  // qoder-checkin 开关（auto_checkin）即时保存 pending
  const [checkinToggleBusy, setCheckinToggleBusy] = useState(false);
  // 多账号签到间隔（qoder_checkin_gap_secs 存 app Settings，随「保存配置」统一提交）
  const [checkinGap, setCheckinGap] = useState(3);
  // 最近一次持久化/加载的 qoder-settings 快照（ref）：toggleCheckin 整文档写回的基底，
  // 避免连带持久化未保存的本地编辑（main 3.7.9 防过期快照语义）；写回成功后就地推进
  // 基底（连续两次单项保存互不回滚）；refresh 成功后、save 成功后的 refresh 也会更新
  const savedSettingsRef = useRef<QoderSettings | null>(null);

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      const st = await api.qoder.settingsGet().catch(() => null);
      setSettings(st);
      // 同步快照基底（main 3.7.9）：refresh 成功后 savedSettingsRef 就地推进
      savedSettingsRef.current = st;
      const app = await api.misc.settingsGet().catch(() => null);
      setCheckinGap(app?.qoder_checkin_gap_secs ?? 3);
    } catch (err) {
      pushToast('error', `读取配置失败：${String(err)}`);
    }
    setRefreshing(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const save = async () => {
    if (!settings) {
      // 配置未加载时静默返回会让用户误以为保存成功（对齐 BuddyApiService 守卫模式）
      pushToast('warn', '配置尚未加载，无法保存（请刷新重试）');
      return;
    }
    // 配置未加载时静默返回会让用户误以为保存成功（对齐 BuddyApiService 守卫模式）
    // 已上移守卫；此处直接落值
    setSaving(true);
    // 双写改顺序执行并按侧区分上报（第四轮审查 L：对齐 BuddySettings 口径——
    // 原 Promise.all 任一失败只弹统一「保存失败」，另一侧可能已落库）
    const saved: string[] = [];
    const failed: string[] = [];
    try {
      await withMinDelay(
        (async () => {
          try {
            await api.qoder.settingsSet(settings);
            saved.push('Qoder 设置');
          } catch (err) {
            failed.push(`Qoder 设置：${String(err)}`);
          }
          try {
            // app Settings 仅落有后端消费的键（qoder_checkin_gap_secs，models.rs/
            // qoder_checkin.rs 消费）；settings_set 为真 patch 合并语义，只发本键
            // （第三轮审查 M：原全量展开 settingsGet 基底存在 TOCTOU 回滚面——
            // 加载后其他通道已改的键会被旧快照静默回滚）。
            // 积分快照与会话合并调度由 scheduler_cfg 驱动，在右侧定时任务卡配置
            //（2026-10-12 审查 P5）
            await api.misc.settingsSet({ qoder_checkin_gap_secs: checkinGap });
            saved.push('签到间隔');
          } catch (err) {
            failed.push(`签到间隔：${String(err)}`);
          }
        })(),
        800,
      );
      if (failed.length === 0) {
        pushToast('success', '配置已保存');
      } else {
        pushToast(
          'error',
          `配置保存部分失败${saved.length > 0 ? `（已落库：${saved.join('、')}）` : ''}——${failed.join('；')}`,
        );
      }
      await refresh();
    } catch (err) {
      // 两侧写错误已被内层 catch 收集进 failed，能到达这里只剩 refresh 抛错
      pushToast('error', `配置已保存，但刷新失败：${String(err)}`);
    } finally {
      setSaving(false);
    }
  };

  // qoder-checkin 开关：绑定 auto_checkin 并即时保存（与定时任务卡其他开关交互一致）。
  // 写回基底用 savedSettingsRef（main 3.7.9 防过期快照）：整文档写回时以最近一次
  // 持久化快照为基底、UI 仅 patch 本次开关字段；成功后就地推进基底，连续两次单项
  // 保存互不回滚。
  // 审查修复：checkin_random 与 auto_checkin 同属「每日自动签到」功能组（同一设置
  // 文档、同一保存入口），从当前 settings 显式携带——否则用户在左列勾选随机签到
  // 未及「保存配置」就点右列即时开关时，未保存的勾选会被持久化快照回退丢弃
  // （UI 与后端同时回退）。qoder 文档无其他未保存编辑面（间隔存 app Settings），
  // 携带同组字段不违背「不连带持久化无关未保存编辑」的基底语义
  const toggleCheckin = async (v: boolean) => {
    if (!settings) return;
    const prev = settings;
    const base = savedSettingsRef.current ?? settings;
    const next = {
      ...base,
      auto_checkin: v,
      checkin_random: settings.checkin_random ?? base.checkin_random,
    };
    setSettings(next);
    setCheckinToggleBusy(true);
    try {
      await withMinDelay(api.qoder.settingsSet(next));
      savedSettingsRef.current = next;
      pushToast('success', v ? '自动签到已启用' : '自动签到已停用');
    } catch (err) {
      setSettings(prev);
      pushToast('error', `保存失败：${String(err)}`);
    } finally {
      setCheckinToggleBusy(false);
    }
  };

  const overrides: Record<string, TaskToggleOverride> | undefined = settings
    ? {
        'qoder-checkin': { checked: settings.auto_checkin, onToggle: toggleCheckin, busy: checkinToggleBusy },
      }
    : undefined;

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="Qoder · 环境配置"
        desc="通用配置 · 定时任务（服务端内置调度器自动执行）"
        actions={
          <>
            <button className="btn-outline" disabled={refreshing} onClick={() => void refresh()}>
              <RefreshCw size={15} className={refreshing ? 'animate-spin' : ''} /> 刷新
            </button>
            <button className="btn-outline" disabled={saving || !settings} onClick={() => void save()}>
              {saving ? <Spinner /> : <Save size={15} />} 保存配置
            </button>
          </>
        }
      />

      {/* 合规提示（固定展示） */}
      <div className="mb-4 flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 p-3 text-xs text-amber-700 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-300">
        <ShieldAlert size={15} className="mt-0.5 shrink-0" />
        <span>
          合规提示：平台条款对「同一设备 / 手机号 / 支付宝账号」多维去重并限制技术手段自动化参与。
          本功能定位为辅助个人账号的日常领取：多账号并发签到、
          设备指纹按「每账号稳定绑定」注入（入池生成一次永不轮换，真实捕获值优先透传，
          不做随机轮换）、请求间隔抖动、失败退避。请自行评估并承担条款风险。
        </span>
      </div>

      <div className="grid items-start gap-4 lg:grid-cols-2">
        {/* 左列：通用配置（自动签到开关；桌面版的应用环境路径为 OS 专属，docker 版不含） */}
        <section className="card p-4">
          <div className="mb-1 flex items-center gap-2">
            <SlidersHorizontal size={16} className="text-violet-500" />
            <span className="font-medium">通用配置</span>
          </div>
          <p className="mb-3 text-xs text-slate-400">
            签到行为开关，改动后点击「保存配置」生效；qoder-checkin 的开关在右侧定时任务卡内即时保存。
          </p>
          <div className="space-y-3">
            <label
              className={`flex items-start gap-2 rounded-lg border p-3 ${
                settings
                  ? 'border-slate-100 dark:border-zinc-800'
                  : 'border-amber-200 bg-amber-50/50 opacity-70 dark:border-amber-500/30 dark:bg-amber-500/5'
              }`}
            >
              <input
                type="checkbox"
                className="mt-0.5"
                disabled={!settings}
                checked={settings?.auto_checkin ?? true}
                onChange={(e) =>
                  setSettings((s) => (s ? { ...s, auto_checkin: e.target.checked } : s))
                }
              />
              <span className="text-sm">
                自动签到（默认开）
                <span className="block text-xs text-slate-400">
                  应用内调度器 qoder-checkin 启用判定（兼启动补签）；多账号并发签到，
                  每账号绑定一份稳定设备指纹（账号页可查看），不同账号以不同设备身份请求，互不影响
                </span>
                {!settings && (
                  <span className="mt-1 block text-xs text-amber-600 dark:text-amber-400">
                    qoder-settings 加载失败，当前显示为默认值且不可修改；请点右上角「刷新」重试
                  </span>
                )}
              </span>
            </label>

            {/* 随机签到开关（checkin_random，3.9.11 移植；独立兄弟节点避免嵌套 label 回归；
                随「保存配置」统一提交，qoder-checkin 调度读该字段决定随机/固定模式） */}
            <label
              className={`flex items-start gap-2 rounded-lg border p-3 ${
                settings
                  ? 'border-slate-100 dark:border-zinc-800'
                  : 'border-amber-200 bg-amber-50/50 opacity-70 dark:border-amber-500/30 dark:bg-amber-500/5'
              }`}
            >
              <input
                type="checkbox"
                className="mt-0.5"
                disabled={!settings}
                checked={settings?.checkin_random ?? false}
                onChange={(e) =>
                  setSettings((s) => (s ? { ...s, checkin_random: e.target.checked } : s))
                }
              />
              <span className="text-sm">
                随机签到（默认关）
                <span className="block text-xs text-slate-400">
                  {settings?.checkin_random === true
                    ? '开启：每天为每个账号规划随机签到时刻（白天为主、账号 ≥5 固定 1 个晚间），固定时刻不生效'
                    : '关闭：每天按 qoder-checkin 固定时刻自动签到（默认 10:15）'}
                </span>
              </span>
            </label>

            {/* 多账号签到间隔（qoder_checkin_gap_secs 存 app Settings，随「保存配置」统一提交） */}
            <div className="rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <label className="label">账号间隔（秒）</label>
              <div className="flex items-center gap-3">
                <input
                  type="number"
                  min={0}
                  max={600}
                  className="input w-20"
                  value={checkinGap}
                  onChange={(e) => {
                    if (e.target.value === '') return; // 清空输入中间态不落值
                    const n = Math.min(600, Math.max(0, Math.floor(Number(e.target.value))));
                    setCheckinGap(Number.isFinite(n) ? n : 3);
                  }}
                />
                <span className="text-xs text-slate-400">
                  多账号串行签到的间隔，默认 3 秒防频控，0 = 关闭
                </span>
              </div>
            </div>
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          {/* 积分快照 / 会话流水合并（docker 版）：服务端内置调度器统一周期执行，
              仅右侧定时任务卡可配置（2026-10-12 审查 P5：原四模式/保留窗表单写入
              的 app Settings 键后端零消费，假面板已裁剪为只读指引） */}
          <div className="rounded-lg border border-slate-100 bg-slate-50 p-3 text-xs leading-relaxed text-slate-500 dark:border-zinc-800 dark:bg-zinc-900 dark:text-zinc-400">
            <span className="font-medium text-slate-600 dark:text-zinc-300">积分快照 / 会话流水合并：</span>
            docker 版由服务端内置调度器统一周期执行——积分快照每日拉取全部账号余额写入快照
            （积分看板趋势数据源，无账号静默跳过、失败 30 分钟后自动重试）；会话流水每 6 小时
            将早于保留窗的请求级记录按「日期 + 账号 + 会话说明」合并为单行（积分与 token 合计
            不变，幂等可重跑）。启停与执行时刻请在右侧「定时任务」卡调整对应任务
            （qoder-credits-snapshot / qoder-sessions-compact）。
          </div>
        </section>

        {/* 右列：定时任务（开关与执行时刻即时保存，含最近执行状态；推荐配置 = 全部启用 + 默认时刻） */}
        <SchedulerTasksCard
          taskKeys={['qoder-checkin', 'qoder-refresh', 'qoder-credits-snapshot', 'qoder-catalog-sync', 'qoder-sessions-compact']}
          overrides={overrides}
          desc="服务端内置调度器自动执行，覆盖每日签到 / 凭证定时刷新 / 积分快照 / 模型目录同步 / 会话流水合并。推荐保持全部启用。"
          // 随机签到开启或签到停用时锁定 qoder-checkin 固定时刻输入（与 Settings.tsx
          // Trae 口径对齐；停用态锁定对齐 main 审查修复：开关关 = 调度器不执行该任务）
          timeLockedTitles={
            settings?.auto_checkin === false
              ? { 'qoder-checkin': '签到已停用，启用后可编辑' }
              : settings?.checkin_random === true
                ? { 'qoder-checkin': '随机签到已开启：按每日随机时刻执行，固定时刻不生效' }
                : undefined
          }
        />
      </div>
    </div>
  );
}
