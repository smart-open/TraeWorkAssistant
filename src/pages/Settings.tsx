import { useEffect, useRef, useState } from 'react';
import { Save, RotateCcw, ClipboardCheck } from 'lucide-react';
import PageHeader from '../components/PageHeader';
import SchedulerTasksCard from '../components/SchedulerTasksCard';
import { useAppStore } from '../store';
import { withMinDelay } from '../lib/delay';
import type { Settings as SettingsType } from '../types';

/**
 * Trae · 环境配置：签到行为 + 定时任务（自动续期 / 自动签到 / 自动同步服务器数据）。
 * 全局配置（通知渠道 / IP 允许列表 / 管理员令牌）已迁至左下角系统图标的
 * 「系统设置 → 安全与管理」；外观 / 语言 / 通用在「系统设置」Tab。
 */
export default function Settings() {
  const settings = useAppStore((s) => s.settings);
  const saveSettings = useAppStore((s) => s.saveSettings);
  const refreshSettings = useAppStore((s) => s.refreshSettings);
  const toast = useAppStore((s) => s.pushToast);

  // 本地表单状态：用户编辑后点击「保存」才持久化，避免每次按键都写文件
  const [form, setForm] = useState<SettingsType | null>(null);
  // form 与 store settings 的同步基线：form 等于基线（用户未编辑）时跟随外部变化回填，
  // 防止挂载时旧快照把系统设置弹框等外部通道刚保存的值覆盖回滚
  const baselineRef = useRef<SettingsType | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    void refreshSettings();
  }, [refreshSettings]);

  // settings 加载/变化时同步 form：仅初始化与「用户未编辑且与最新值有差异」两种情形
  useEffect(() => {
    if (!settings) return;
    if (!form) {
      setForm(settings);
      baselineRef.current = settings;
      return;
    }
    const unchanged = JSON.stringify(form) === JSON.stringify(baselineRef.current);
    const drifted = JSON.stringify(form) !== JSON.stringify(settings);
    if (unchanged && drifted) {
      setForm(settings);
      baselineRef.current = settings;
    }
  }, [settings, form]);

  const dirty = form != null && settings != null && JSON.stringify(form) !== JSON.stringify(settings);

  const update = <K extends keyof SettingsType>(key: K, val: SettingsType[K]) => {
    setForm((prev) => (prev ? { ...prev, [key]: val } : prev));
  };

  const save = async () => {
    if (!form) return;
    // 审查修复：只提交与基线的差异键（store 层 patch 方针）——全量发送会把其他
    // 通道（系统设置弹框等）在挂载后刚保存的字段回滚成本页旧值；baselineRef 为
    // 空时（异常形态）退回全量保持原行为
    const baseline = baselineRef.current;
    const patch: Record<string, unknown> = {};
    if (baseline) {
      for (const k of Object.keys(form) as (keyof SettingsType)[]) {
        if (JSON.stringify(form[k]) !== JSON.stringify(baseline[k])) {
          patch[k] = form[k];
        }
      }
    }
    const payload = baseline ? (patch as Partial<SettingsType>) : form;
    setSaving(true);
    try {
      await withMinDelay(saveSettings(payload));
      baselineRef.current = form; // 保存成功后以提交内容为新基线，恢复对外部变化的跟随
      toast('success', '配置已保存');
    } catch {
      /* toast 已发出 */
    } finally {
      setSaving(false);
    }
  };

  const reset = () => {
    if (settings) {
      setForm({ ...settings });
      baselineRef.current = settings;
    }
  };

  if (!form) {
    return (
      <div className="animate-fade-in">
        <PageHeader title="Trae · 环境配置" />
        <div className="text-sm text-slate-500">加载中…</div>
      </div>
    );
  }

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="Trae · 环境配置"
        desc="签到行为 · 定时任务"
        actions={
          dirty ? (
            <div className="flex items-center gap-2">
              <span className="text-xs text-amber-500">有未保存的更改</span>
              <button onClick={reset} className="btn-outline">
                <RotateCcw size={15} /> 撤销
              </button>
              <button onClick={save} disabled={saving} className="btn-primary">
                <Save size={15} /> {saving ? '保存中…' : '保存'}
              </button>
            </div>
          ) : (
            <button onClick={save} disabled={saving || !dirty} className="btn-outline opacity-50">
              <Save size={15} /> 已保存
            </button>
          )
        }
      />

      <div className="grid items-start gap-4 md:grid-cols-2">
        {/* 左列：签到行为 */}
        <section className="card p-4">
          <div className="mb-1 flex items-center gap-2">
            <ClipboardCheck size={16} className="text-brand-500" />
            <h3 className="font-medium">签到行为</h3>
          </div>
          <p className="mb-3 text-xs text-slate-400">批量签到时的默认跳过策略与重试参数，对所有签到入口生效。</p>
          <div className="space-y-3 text-sm">
            <label className="flex items-start gap-2">
              <input
                type="checkbox"
                className="mt-1"
                checked={form.checkin_skip_checked}
                onChange={(e) => update('checkin_skip_checked', e.target.checked)}
              />
              <span>
                默认跳过今日已签账号
                <span className="block text-xs text-slate-400">推荐开启：已签账号自动跳过，不重复请求</span>
              </span>
            </label>
            <label className="flex items-start gap-2">
              <input
                type="checkbox"
                className="mt-1"
                checked={form.checkin_skip_expired}
                onChange={(e) => update('checkin_skip_expired', e.target.checked)}
              />
              <span>
                默认跳过 JWT 过期账号
                <span className="block text-xs text-slate-400">推荐开启：过期账号先续期再签到，避免无效请求</span>
              </span>
            </label>
            <div className="rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <label className="label">失败重试次数</label>
              <div className="flex items-center gap-3">
                <input
                  type="number"
                  value={form.retry}
                  onChange={(e) => update('retry', Math.min(5, Math.max(0, Number(e.target.value) || 0)))}
                  className="input w-24"
                  min={0}
                  max={5}
                />
                <span className="text-xs text-slate-400">推荐 1 次：签到失败后自动重试（0–5）</span>
              </div>
            </div>
            <div className="rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <label className="label">账号间隔（秒）</label>
              <div className="flex items-center gap-3">
                <input
                  type="number"
                  min={0}
                  max={600}
                  value={form.trae_checkin_gap_secs ?? 3}
                  onChange={(e) => {
                    if (e.target.value === '') return; // 清空输入中间态不落值
                    const n = Math.min(600, Math.max(0, Math.floor(Number(e.target.value))));
                    update('trae_checkin_gap_secs', Number.isFinite(n) ? n : 3);
                  }}
                  className="input w-24"
                />
                <span className="text-xs text-slate-400">
                  多账号串行签到的间隔，默认 3 秒防频控，0 = 关闭
                </span>
              </div>
            </div>
            {/* issue #255 + 随机签到（3.9.11 移植）：Trae 每日签到总闸与随机时刻 */}
            <div className="rounded-lg bg-slate-50 px-3 py-2.5 dark:bg-zinc-900">
              <label className="label">每日定时签到</label>
              <div className="mt-1.5 flex flex-wrap items-center gap-4">
                <label className="flex cursor-pointer items-center gap-1.5 text-sm">
                  <input
                    type="checkbox"
                    checked={form.trae_checkin_enabled !== false}
                    onChange={(e) => update('trae_checkin_enabled', e.target.checked)}
                  />
                  启用
                </label>
                <label className="flex cursor-pointer items-center gap-1.5 text-sm">
                  <input
                    type="checkbox"
                    checked={form.trae_checkin_random === true}
                    onChange={(e) => update('trae_checkin_random', e.target.checked)}
                  />
                  随机签到
                </label>
                <span className="text-xs text-slate-400">
                  {form.trae_checkin_enabled === false
                    ? '已关闭：服务端调度器与 CLI 计划任务均不再执行 Trae 每日签到'
                    : form.trae_checkin_random
                      ? '开启：每天为每个账号规划随机签到时刻（白天为主，账号 ≥5 固定 1 个晚间），固定时刻不生效'
                      : '按「定时任务」中 trae-checkin 的固定时刻执行'}
                </span>
              </div>
            </div>

            {/* issue #277：cloud_agent 通道 BASE_KEY 手动录入（docker 版无本地客户端
                自动提取/探针，仅手动录入 + 环境变量两种来源） */}
            <div>
              <label className="label">Agent 通道 BASE_KEY</label>
              <input
                type="text"
                value={form.trae_agent_base_key ?? ''}
                onChange={(e) => update('trae_agent_base_key', e.target.value.trim() || null)}
                placeholder="64 位 hex（cloud_agent 通道加密密钥）"
                className="input"
              />
              {/* L 审查修复：录入即时格式校验（不阻断保存，后端仍兜底回退） */}
              {form.trae_agent_base_key && !/^[0-9a-fA-F]{64}$/.test(form.trae_agent_base_key) && (
                <p className="mt-1 text-xs text-red-500">格式非法：需 64 位 hex（当前值将被后端回退忽略）</p>
              )}
              <p className="mt-1 text-xs text-slate-400">
                cloud_agent 通道加密密钥（64 位 hex，全局一份、所有账号共用）。优先级：此处手动录入 &gt; 环境变量 TRAE_AGENT_BASE_KEY &gt; 自动提取落盘槽（后端写入，前端不编辑）&gt; 后端内置参考 key 兜底。一般无需手动录入：内置兜底已使加密通道通常可用；仅当上游换版导致加密被拒（日志可见自动降级明文）时，才需录入从新版客户端提取的 key，或设置环境变量 TRAE_AGENT_BASE_KEY。加密被上游拒绝时自动降级明文重发。
              </p>
              <p className="mt-1 text-xs text-slate-400">
                也可改用环境变量 <code className="text-[11px]">TRAE_AGENT_BASE_KEY</code> 配置（值为此处的 64 位 hex，作用相同：配置后走加密模式）。适合多机批量部署 / 不想在配置文件留存 key 的场景。
              </p>
            </div>
          </div>
        </section>

        {/* 右列：定时任务（开关即时保存，含最近执行状态；推荐配置 = 全部启用） */}
        <SchedulerTasksCard
          taskKeys={['trae-jwt-renew', 'models-sync', 'trae-checkin', 'trae-credits-snapshot']}
          desc="服务端内置调度器每日自动执行，覆盖自动续期 / 自动签到 / 自动同步服务器数据（模型列表 + 积分看板）。推荐保持全部启用。"
          // 随机签到开启或签到停用时锁定 trae-checkin 固定时刻输入（与 CodeArts/
          // BuddyAi 页 disabled 口径对齐；停用态对齐 main 审查修复：开关关 =
          // 调度器与 CLI 计划任务均不执行该任务）
          timeLockedTitles={
            form.trae_checkin_enabled === false
              ? { 'trae-checkin': '签到已停用，启用后可编辑' }
              : form.trae_checkin_random === true
                ? { 'trae-checkin': '随机签到已开启：按每日随机时刻执行，固定时刻不生效（开关随「保存配置」落库生效）' }
                : undefined
          }
        />
      </div>

      {/* 看板展示（issue #82 T6.1）：会话明细概述开关 */}
      <section className="card p-4">
        <div className="mb-1 flex items-center gap-2">
          <h3 className="font-medium">看板展示</h3>
        </div>
        <p className="mb-3 text-xs text-slate-400">用量看板「会话明细」的展示选项，改动后点击保存生效。</p>
        <label className="flex items-start gap-2 text-sm">
          <input
            type="checkbox"
            className="mt-1"
            checked={form.sessions_preview_enabled}
            onChange={(e) => update('sessions_preview_enabled', e.target.checked)}
          />
          <span>
            会话明细显示首条消息概述
            <span className="block text-xs text-slate-400">
              显示「会话说明」列（首条消息截断 200 字符）；关闭仅隐藏展示，不删除缓存
            </span>
          </span>
        </label>
      </section>
    </div>
  );
}
