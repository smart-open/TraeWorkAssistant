import { useCallback, useEffect, useRef, useState } from 'react';
import { Save, RefreshCw, CalendarClock, ScanSearch } from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import SchedulerTasksCard, { type TaskToggleOverride } from '../../components/SchedulerTasksCard';
import { Spinner } from '../../components/ui';
import { api } from '../../lib/tauri';
import { useAppStore } from '../../store';
import { withMinDelay } from '../../lib/delay';
import type { Settings, WorkBuddySettings } from '../../types';

/**
 * Buddy · 环境配置（§3.7.5，F-55/F-59/F-13）：
 * 定时任务（自动签到和成长 / 自动续期 / 自动同步服务器数据，开关与执行时刻即时保存）+
 * 签到参数（保活阈值 / 惰性刷新）+ 本机 auth 文件路径（「扫描本机账号」数据源）。
 * wb-checkin 开关绑定 WorkBuddySettings.auto_checkin（单源：同时门控定时签到与启动补签）；
 * 失败通知渠道已并入全局「通知渠道」（系统设置弹框，Trae / Buddy 共用）。
 * auth 文件路径：桌面版默认扫描本机客户端布局，Web/Docker 版须将宿主机客户端
 * auth 文件挂载进容器后在此填写容器内路径（settings_set 为 patch 合并语义）。
 */
export default function BuddySettings() {
  const pushToast = useAppStore((s) => s.pushToast);
  const [settings, setSettings] = useState<WorkBuddySettings | null>(null);
  const [saving, setSaving] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  // wb-checkin 开关（auto_checkin）即时保存 pending
  const [checkinToggleBusy, setCheckinToggleBusy] = useState(false);
  // 本机 auth 文件路径（存全局 Settings.wb_auth_file_path，随「保存配置」统一提交）
  const [authPath, setAuthPath] = useState('');
  // 最近一次持久化/加载的 settings 快照（ref）：toggleCheckin 整文档写回的基底，
  // 避免连带持久化未保存的本地编辑（main 3.7.9 防过期快照语义）；写回成功后就地
  // 推进基底（连续两次单项保存互不回滚）；refresh 成功后、save 成功后的 refresh 也会更新
  const savedSettingsRef = useRef<WorkBuddySettings | null>(null);

  const refresh = useCallback(async () => {
    setRefreshing(true);
    try {
      const st = await api.workbuddy.settingsGet().catch(() => null);
      setSettings(st);
      // 最近持久化/加载快照推进（toggleCheckin 写回基底，见 ref 声明处注释）
      savedSettingsRef.current = st;
      const app = await api.misc.settingsGet().catch(() => null);
      setAuthPath(app?.wb_auth_file_path ?? '');
      // 多账号签到/成长间隔存 app Settings（与签到共用，随「保存配置」统一提交）
      setCheckinGap(app?.wb_checkin_gap_secs ?? 3);
      setCheckinRandom(app?.wb_checkin_random ?? false);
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
    if (!settings) return;
    setSaving(true);
    // 双写改顺序执行并按侧区分上报（审查 M）：原 Promise.all 任一失败只弹统一
    // 「保存失败」，但另一侧可能已落库——部分成功无提示会让用户误判全失败重复
    // 重试，或误以为未保存
    const saved: string[] = [];
    const failed: string[] = [];
    try {
      await withMinDelay(
        (async () => {
          try {
            await api.workbuddy.settingsSet(settings);
            saved.push('WorkBuddy 设置');
          } catch (err) {
            failed.push(`WorkBuddy 设置：${String(err)}`);
          }
          try {
            // settings_set 为真 patch 合并语义（misc.rs kv_update 逐键 insert）：
            // 只发本页消费的三个键（第三轮审查 M：原全量展开 settingsGet 基底存在
            // TOCTOU 回滚面——加载后其他通道已改的键会被旧快照静默回滚）
            await api.misc.settingsSet({
              wb_auth_file_path: authPath.trim() || null,
              wb_checkin_gap_secs: checkinGap,
              wb_checkin_random: checkinRandom,
            });
            saved.push('签到参数');
          } catch (err) {
            failed.push(`签到参数（auth 路径 / 账号间隔 / 随机签到）：${String(err)}`);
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

  const patch = (p: Partial<WorkBuddySettings>) => {
    setSettings((prev) => (prev ? { ...prev, ...p } : prev));
  };

  // 多账号签到/成长间隔（app Settings 侧 state，随「保存配置」统一提交）
  const [checkinGap, setCheckinGap] = useState(3);
  // 随机签到开关（wb_checkin_random 存 app Settings，3.9.11 移植；随「保存配置」统一提交）
  const [checkinRandom, setCheckinRandom] = useState(false);

  // wb-checkin 开关：绑定 auto_checkin 并即时保存（与定时任务卡其他开关交互一致）。
  // 整文档写回以 savedSettingsRef（最近持久化/加载快照，缺失时回退当前 settings）为
  // 基底、仅叠加本次开关——不可 spread 实时 settings：其中含签到参数卡已改但未随
  // 「保存配置」落盘的本地编辑（keepalive_days 等），连带提交违背「随保存配置生效」语义
  const toggleCheckin = async (v: boolean) => {
    if (!settings) return;
    const prev = settings;
    const next = { ...(savedSettingsRef.current ?? settings), auto_checkin: v };
    patch({ auto_checkin: v });
    setCheckinToggleBusy(true);
    try {
      await withMinDelay(api.workbuddy.settingsSet(next));
      // 成功后就地推进基底快照：settingsSet 为整文档替换，若仍以旧快照为基底，
      // 连续两次单项保存会把上一次已落盘的字段回滚丢失
      savedSettingsRef.current = next;
      pushToast('success', v ? '自动签到和成长已启用' : '自动签到和成长已停用');
    } catch (err) {
      setSettings(prev);
      pushToast('error', `保存失败：${String(err)}`);
    } finally {
      setCheckinToggleBusy(false);
    }
  };

  const overrides: Record<string, TaskToggleOverride> | undefined = settings
    ? {
        'wb-checkin': { checked: settings.auto_checkin, onToggle: toggleCheckin, busy: checkinToggleBusy },
      }
    : undefined;

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="Buddy · 环境配置"
        desc="定时任务 · 签到参数 · 本机 auth 文件（失败通知在系统设置 → 通知渠道配置）"
        actions={
          <>
            <button className="btn-outline" onClick={() => void refresh()} disabled={refreshing}>
              <RefreshCw size={15} className={refreshing ? 'animate-spin' : ''} /> 刷新
            </button>
            <button className="btn-outline" onClick={() => void save()} disabled={saving || !settings}>
              {saving ? <Spinner /> : <Save size={15} />} 保存配置
            </button>
          </>
        }
      />

      {/* 本机 auth 文件路径（「账号管理 → 扫描本机账号」的数据源）：Web/Docker 版将
          宿主机客户端 auth 文件挂载进容器后填写容器内路径；留空 = 服务端默认布局 */}
      <section className="card mb-4 p-4">
        <div className="mb-1 flex items-center gap-2">
          <ScanSearch size={16} className="text-brand-500" />
          <span className="font-medium">本机 auth 文件（扫描导入）</span>
        </div>
        <p className="mb-3 text-xs text-slate-400">
          「账号管理 → 扫描本机账号」从此文件读取登录凭证。Docker / 远端部署时，请先把宿主机
          WorkBuddy 客户端的 auth 文件（<code className="text-slate-500">%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\workbuddy-desktop.info</code>）
          挂载进容器（如 <code className="text-slate-500">-v /宿主机/auth:/data/auth</code>），再在此填写容器内路径；本地裸跑可留空走默认布局。
        </p>
        <label className="block rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
          <span className="mb-1 block text-xs font-medium text-slate-500">auth 文件路径（容器内绝对路径）</span>
          <input
            type="text"
            className="input w-full font-mono text-xs"
            placeholder="/data/auth/workbuddy-desktop.info（留空 = 服务端默认布局）"
            value={authPath}
            onChange={(e) => setAuthPath(e.target.value)}
          />
          <span className="mt-1 block text-xs text-slate-400">改动后点击右上角「保存配置」生效；客户端退出登录后文件凭证被清空，需重新登录客户端再扫描</span>
        </label>
      </section>

      <div className="grid items-start gap-4 md:grid-cols-2">
        {/* 左列：签到参数（F-55/F-16；wb-checkin 开关在右侧定时任务卡） */}
        <section className="card p-4">
          <div className="mb-1 flex items-center gap-2">
            <CalendarClock size={16} className="text-brand-500" />
            <span className="font-medium">签到参数</span>
          </div>
          <p className="mb-3 text-xs text-slate-400">自动签到与续期的执行参数，改动后点击「保存配置」生效。</p>
          <div className="grid gap-3 lg:grid-cols-2">
            <label className="block rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <span className="mb-1 block text-xs font-medium text-slate-500">保活阈值（天）</span>
              <input
                type="number"
                min={0}
                className="input w-full"
                value={settings?.keepalive_days ?? 0}
                onChange={(e) => patch({ keepalive_days: Number(e.target.value) || 0 })}
              />
              <span className="mt-1 block text-xs text-slate-400">0 = 每天无条件刷新全部带 refreshToken 账号（推荐）</span>
            </label>
            <label className="block rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <span className="mb-1 block text-xs font-medium text-slate-500">惰性刷新（小时）</span>
              <input
                type="number"
                min={1}
                className="input w-full"
                value={settings?.lazy_refresh_hours ?? 24}
                onChange={(e) => patch({ lazy_refresh_hours: Number(e.target.value) || 24 })}
              />
              <span className="mt-1 block text-xs text-slate-400">剩余有效期低于该值才触发刷新（推荐 24）</span>
            </label>
            {/* 多账号签到/成长间隔（wb_checkin_gap_secs 存 app Settings，随「保存配置」统一提交；两轮共用） */}
            <label className="block rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <span className="mb-1 block text-xs font-medium text-slate-500">账号间隔（秒）</span>
              <input
                type="number"
                min={0}
                max={600}
                className="input w-full"
                value={checkinGap}
                onChange={(e) => {
                  if (e.target.value === '') return; // 清空输入中间态不落值
                  const n = Math.min(600, Math.max(0, Math.floor(Number(e.target.value))));
                  setCheckinGap(Number.isFinite(n) ? n : 3);
                }}
              />
              <span className="mt-1 block text-xs text-slate-400">
                多账号串行签到/成长的间隔，默认 3 秒防频控，0 = 关闭
              </span>
            </label>
            {/* 随机签到开关（wb_checkin_random，3.9.11 移植；独立兄弟节点避免嵌套 label） */}
            <div className="rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <span className="mb-1 block text-xs font-medium text-slate-500">随机签到</span>
              <label className="flex cursor-pointer items-center gap-1.5 text-sm">
                <input
                  type="checkbox"
                  checked={checkinRandom}
                  onChange={(e) => setCheckinRandom(e.target.checked)}
                />
                开启随机签到
              </label>
              <span className="mt-1 block text-xs text-slate-400">
                {checkinRandom
                  ? '开启：每天为每个账号规划随机签到时刻（白天为主，账号 ≥5 固定 1 个晚间），固定时刻不生效'
                  : '关闭：按定时任务卡 wb-checkin 的固定时刻自动签到'}
              </span>
            </div>
          </div>
        </section>

        {/* 右列：定时任务（开关与执行时刻即时保存，含最近执行状态；推荐配置 = 全部启用 + 默认时刻） */}
        <SchedulerTasksCard
          taskKeys={['wb-checkin', 'wb-growth', 'wb-renew', 'wb-catalog-sync', 'wb-credits-snapshot']}
          overrides={overrides}
          desc="服务端内置调度器自动执行，覆盖自动签到 / 自动成长 / 自动续期 / 自动同步模型目录与积分看板数据。推荐保持全部启用。"
          // 随机签到开启或签到停用时锁定 wb-checkin 固定时刻输入（与 Settings.tsx
          // Trae 口径对齐；停用态锁定对齐 main 审查修复：开关关 = 调度器不执行该任务）
          timeLockedTitles={
            settings?.auto_checkin === false
              ? { 'wb-checkin': '签到已停用，启用后可编辑' }
              : checkinRandom
                ? { 'wb-checkin': '随机签到已开启：按每日随机时刻执行，固定时刻不生效' }
                : undefined
          }
        />
      </div>
    </div>
  );
}
