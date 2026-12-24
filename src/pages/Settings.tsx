import { useEffect, useRef, useState } from 'react';
import { Calendar, Trash2, Save, Search, RotateCcw, Fingerprint, Clock, AlertTriangle, SlidersHorizontal, ListChecks } from 'lucide-react';
import PageHeader from '../components/PageHeader';
import { Modal } from '../components/ui';
import { useAppStore } from '../store';
import { api } from '../lib/tauri';
import { withMinDelay } from '../lib/delay';
import type { Settings as SettingsType, TraeAgentKeyStatus } from '../types';

/**
 * 环境配置页：应用安装路径、签到行为、定时任务与设备标识重置。
 * 外观 / 语言 / 通用与通知 / 通知渠道（F-19，Trae 与 Buddy 共用）/ 代理配置位于左下角系统图标的「系统设置」弹框。
 */
export default function Settings() {
  const settings = useAppStore((s) => s.settings);
  const saveSettings = useAppStore((s) => s.saveSettings);
  const refreshSettings = useAppStore((s) => s.refreshSettings);
  const resetDeviceIds = useAppStore((s) => s.resetDeviceIds);
  const deviceResetActive = useAppStore((s) => s.deviceResetActive);
  const deviceResetProgress = useAppStore((s) => s.deviceResetProgress);
  const toast = useAppStore((s) => s.pushToast);
  // F-75 M0-0.5/M2-2.4：Windows 专属入口（schtasks 注册等）按平台标志隐藏
  const platform = useAppStore((s) => s.platform);

  const [taskInfo, setTaskInfo] = useState<string>('');
  const [busyTask, setBusyTask] = useState(false);
  const [querying, setQuerying] = useState(false);
  const [detectingCn, setDetectingCn] = useState(false);
  // issue #277：cloud_agent BASE_KEY 探针中状态 + 最近一次解析状态快照
  const [probingKey, setProbingKey] = useState(false);
  const [keyStatus, setKeyStatus] = useState<TraeAgentKeyStatus | null>(null);

  // 确认弹窗状态
  const [confirmUnregister, setConfirmUnregister] = useState(false);
  const [confirmResetDevice, setConfirmResetDevice] = useState(false);

  // 本地表单状态：用户编辑后点击「保存」才持久化，避免每次按键都写文件
  const [form, setForm] = useState<SettingsType | null>(null);
  // form 与 store settings 的同步基线：form 等于基线（用户未编辑）时跟随外部变化回填，
  // 防止挂载时旧快照把系统设置弹框等外部通道刚保存的值覆盖回滚
  const baselineRef = useRef<SettingsType | null>(null);
  const [saving, setSaving] = useState(false);
  // 审查修复（A）：探针回填守卫读最新 form 的 ref——autoFetchBaseKey 是异步闭包，
  // 直接读渲染期 form 会在探针在途期间用旧值判定，覆盖用户刚键入的 BASE_KEY
  const formRef = useRef<SettingsType | null>(null);
  useEffect(() => {
    formRef.current = form;
  }, [form]);
  // 审查修复（B）：keyStatus 写入序号——挂载拉取、保存后刷新与探针并发时，
  // 仅允许最新一次请求写入，慢响应不覆盖新结果
  const keyStatusReq = useRef(0);
  const fetchKeyStatus = async () => {
    const req = ++keyStatusReq.current;
    try {
      const st = await api.env.traeAgentKeyStatus();
      if (req === keyStatusReq.current) setKeyStatus(st);
    } catch {
      /* 状态徽标非关键路径，失败静默 */
    }
  };

  useEffect(() => {
    void refreshSettings();
    // F-75 审查修复 #4：schtasks 状态查询仅 Windows 发起（mac 调用会报错误弹 toast）
    if (platform === 'windows') void query();
    // issue #277：环境配置页挂载时拉一次 BASE_KEY 解析状态（来源徽标展示）。
    // mac 兼容：trae_agent 状态查询为纯文件扫描，定位不到 harness.dll 优雅回落
    // 明文通道徽标，mac 可安全调用
    void fetchKeyStatus();
    // eslint-disable-next-line react-hooks/exhaustive-deps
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
      // 审查修复：保存成功后刷新 BASE_KEY 状态徽标（手动录入/清除后即时反映新来源，
      // 清掉 manual_invalid 红字残留；快路径无网络，失败静默不影响保存结果）
      await fetchKeyStatus();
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

  // 注册时间复用应用内调度时刻（trae_checkin_hhmm）：schtasks 与调度器共用同一配置值。
  // form 是编辑态：若时刻已改但未「保存设置」，schtasks 注册新值而内置调度器仍按
  // 存储值运行（两执行器分叉），toast 需明示这一边界
  const register = async () => {
    const hhmm = form?.trae_checkin_hhmm || '09:00';
    setBusyTask(true);
    try {
      await withMinDelay(api.misc.taskRegister(hhmm));
      const unsaved =
        form != null && settings != null && form.trae_checkin_hhmm !== settings.trae_checkin_hhmm;
      toast(
        'success',
        unsaved
          ? `已注册每日 ${hhmm} 签到（内置调度器在底部「保存设置」后才使用该时刻）`
          : `已注册每日 ${hhmm} 自动签到`,
      );
      await query();
    } catch (e) {
      const msg = String(e);
      // 长错误信息（含换行）在 taskInfo 区域展示，toast 只给简短提示
      if (msg.includes('\n')) {
        setTaskInfo(`❌ ${msg}`);
        toast('error', '注册失败：权限不足，请查看下方详细解决方案');
      } else {
        toast('error', `注册失败：${msg}`);
      }
    } finally {
      setBusyTask(false);
    }
  };

  const unregister = async () => {
    setConfirmUnregister(false);
    setBusyTask(true);
    try {
      await withMinDelay(api.misc.taskUnregister());
      toast('info', '计划任务已删除');
      setTaskInfo('');
    } catch (e) {
      toast('error', `删除失败：${String(e)}`);
    } finally {
      setBusyTask(false);
    }
  };

  const query = async () => {
    setQuerying(true);
    try {
      const r = await withMinDelay(api.misc.taskStatus());
      setTaskInfo(r);
    } catch (e) {
      setTaskInfo(`查询失败：${String(e)}`);
      toast('error', `查询失败：${String(e)}`);
    } finally {
      setQuerying(false);
    }
  };

  // F-01 探测来源中文标签
  const LOCATE_SOURCE_LABEL: Record<string, string> = {
    settings: '手动指定',
    registry: '注册表',
    default: '默认路径',
    process: '运行进程',
  };

  // issue #277：BASE_KEY 来源中文标签（plaintext = 无任何 key 来源，走明文通道）
  const KEY_SOURCE_LABEL: Record<string, string> = {
    manual: '手动录入',
    env: '环境变量',
    auto: '自动提取',
    builtin: '内置参考 key',
    plaintext: '明文通道',
  };

  // issue #277：自动获取 BASE_KEY（定位本地 Trae 客户端 → harness.dll 扫描候选
  // → 零积分探针验证），找到且输入框为空时自动回填；同时把探针结论 toast 给用户
  const autoFetchBaseKey = async () => {
    setProbingKey(true);
    try {
      const req = ++keyStatusReq.current;
      const r = await withMinDelay(api.env.traeAgentKeyProbe());
      // 审查修复（B）：仅当仍是最新一次请求才写入，挂载慢响应不覆盖探针结果
      if (req === keyStatusReq.current) setKeyStatus(r);
      // 仅当探针通过、且探针验证的就是自动提取值（手动/环境变量均未配置）时才
      // 自动回填——dll 扫描候选可能不止一个且首个未必正确，未经探针验证的候选
      // 回填保存后会覆盖已验证来源（审查修复：原实现扫到即回填，不校验探针结论；
      // 输入框判空改读 formRef，探针在途期间用户键入的值不会被旧闭包判定覆盖回填）
      if (r.auto_key && r.probe_result?.ok && !r.manual_set && !r.env_set && !formRef.current?.trae_agent_base_key) {
        update('trae_agent_base_key', r.auto_key);
        // 审查修复：回填与探针通过合并为一条 toast；后端探针成功已 set_auto_key
        // 即时生效（本次运行），文案如实说明持久化需点击「保存」
        toast(
          'success',
          `已自动配置并即时生效（本次运行），点击『保存』后持久化（当前生效：${KEY_SOURCE_LABEL[r.resolved_source] ?? r.resolved_source} ${r.resolved_key_masked}）`,
        );
      } else if (r.probe_result) {
        if (r.probe_result.ok) {
          toast('success', `BASE_KEY 探针通过（当前生效：${KEY_SOURCE_LABEL[r.resolved_source] ?? r.resolved_source} ${r.resolved_key_masked}）`);
        } else if (r.probe_result.not_applicable === true) {
          // 审查修复：明文模式（未配置 key）探针不适用，非失败——判定改用后端恒写的
          // not_applicable 布尔字段，不再耦合「无需探针」文案
          toast('info', r.probe_result.message ?? '未配置 BASE_KEY（当前明文通道），无需探针');
        } else {
          toast('error', `BASE_KEY 探针失败：${r.probe_result.message ?? '未知原因'}${r.auto_key && !r.manual_set && !r.env_set ? '（本地客户端扫描到候选但未通过验证，请勿盲信，可手动核验 harness.dll 中的 64 位 hex）' : ''}`);
        }
      } else if (!r.auto_key && !r.manual_set && !r.env_set) {
        toast('info', r.guidance ?? '未配置 BASE_KEY（当前明文通道）：请手动录入 64 位 hex，或设置环境变量 TRAE_AGENT_BASE_KEY');
      } else if (!r.auto_key) {
        toast('info', '本地客户端未提取到候选 key，沿用当前生效配置（手动/环境变量）');
      }
    } catch (e) {
      toast('error', `自动获取失败：${String(e)}`);
    } finally {
      setProbingKey(false);
    }
  };

  const detectTraeCn = async () => {
    setDetectingCn(true);
    try {
      const r = await withMinDelay(api.env.locate('trae'));
      if (r.exe) {
        update('trae_cn_path', r.exe);
        toast('success', `已自动定位并填入 Trae 路径（${LOCATE_SOURCE_LABEL[r.source] ?? r.source}${r.version ? `，版本 ${r.version}` : ''}）`);
      } else {
        toast(
          'info',
          platform === 'macos'
            ? '未检测到 Trae，请手动指定 .app 应用路径（如 /Applications/Trae CN.app）'
            : '未检测到 Trae，请手动指定 exe 路径（自定义安装目录时常见，可右键快捷方式「打开文件所在位置」获取）',
        );
      }
    } catch (e) {
      toast('error', `检测失败：${String(e)}`);
    } finally {
      setDetectingCn(false);
    }
  };

  const handleResetDeviceIds = async () => {
    setConfirmResetDevice(false);
    await resetDeviceIds('Trae');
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
        desc="应用安装路径、签到行为、定时任务与设备标识"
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
        {/* 左列：通用配置（应用环境 + 签到行为 + 设备标识重置） */}
        <section className="card p-4">
          <div className="mb-3 flex items-center gap-2">
            <SlidersHorizontal size={16} className="text-emerald-500" />
            <h2 className="font-medium">通用配置</h2>
          </div>

          <h3 className="mb-1 font-medium">应用环境</h3>
          <p className="mb-3 text-xs text-slate-400">
            Trae 客户端的安装路径，用于「打开应用」与「切换账号」时定位客户端；留空将自动探测。
          </p>
          <div className="space-y-3 text-sm">
            <div>
              <label className="label">Trae 安装路径</label>
              <div className="flex items-center gap-2">
                <input
                  type="text"
                  value={form.trae_cn_path ?? ''}
                  onChange={(e) => update('trae_cn_path', e.target.value.trim() || null)}
                  placeholder={
                    platform === 'macos'
                      ? '默认 /Applications/Trae CN.app'
                      : '默认 C:\\Users\\你\\AppData\\Local\\Programs\\Trae CN\\Trae CN.exe'
                  }
                  className="input flex-1"
                />
                <button onClick={detectTraeCn} disabled={detectingCn} className="btn-outline shrink-0">
                  <Search size={15} /> {detectingCn ? '检测中…' : '自动检测'}
                </button>
              </div>
              <p className="mt-1 text-xs text-slate-400">
                {platform === 'macos' ? 'Trae 客户端（Trae CN）的 .app 应用路径。' : 'Trae 客户端（Trae CN）的 exe 路径。'}
              </p>
            </div>
            <div>
              <label className="label">Agent 通道 BASE_KEY</label>
              <div className="flex items-center gap-2">
                <input
                  type="text"
                  value={form.trae_agent_base_key ?? ''}
                  onChange={(e) => update('trae_agent_base_key', e.target.value.trim() || null)}
                  placeholder="64 位 hex（cloud_agent 通道加密密钥）"
                  className="input flex-1"
                />
                <button onClick={autoFetchBaseKey} disabled={probingKey} className="btn-outline shrink-0">
                  <Search size={15} /> {probingKey ? '获取中…' : '自动获取'}
                </button>
              </div>
              {/* L 审查修复：录入即时格式校验（不阻断保存，后端仍兜底回退） */}
              {form.trae_agent_base_key && !/^[0-9a-fA-F]{64}$/.test(form.trae_agent_base_key) && (
                <p className="mt-1 text-xs text-red-500">格式非法：需 64 位 hex（当前值将被后端回退忽略）</p>
              )}
              <p className="mt-1 text-xs text-slate-400">
                {platform === 'macos'
                  ? 'cloud_agent 通道加密密钥（64 位 hex，全局一份、所有账号共用）。优先级：此处手动录入 > 环境变量 TRAE_AGENT_BASE_KEY > 「自动获取」（macOS 上仅探针验证内置参考 key——harness.dll 自动提取为 Windows 客户端布局专属）；全部未配置时走明文 JSON 通道，加密通道被上游拒绝时自动降级明文重发。'
                  : 'cloud_agent 通道加密密钥（64 位 hex，全局一份、所有账号共用）。优先级：此处手动录入 > 环境变量 TRAE_AGENT_BASE_KEY > 本地客户端自动提取（启动时自动提取并通过探针验证后也会回填此处）；全部未配置时走明文 JSON 通道，加密通道被上游拒绝时自动降级明文重发。'}
              </p>
              {platform === 'macos' ? (
                <p className="mt-1 text-xs text-slate-400">
                  也可改用环境变量 <code className="text-[11px]">TRAE_AGENT_BASE_KEY</code> 配置（值为此处的 64 位 hex，作用相同：配置后走加密模式）。macOS 设置方式：在启动本应用的 shell 会话中 <code className="text-[11px]">export TRAE_AGENT_BASE_KEY 你的64位hex</code>，或 <code className="text-[11px]">launchctl setenv TRAE_AGENT_BASE_KEY 你的64位hex</code>——需重启本应用生效；优先级低于此处手动录入，两者都配置时以手动录入为准。
                </p>
              ) : (
                <p className="mt-1 text-xs text-slate-400">
                  也可改用环境变量 <code className="text-[11px]">TRAE_AGENT_BASE_KEY</code> 配置（值为此处的 64 位 hex，作用相同：配置后走加密模式）。设置方式：系统「环境变量」面板新增该变量，或命令行 <code className="text-[11px]">setx TRAE_AGENT_BASE_KEY 你的64位hex</code>——注意 setx 只对新启动的进程生效，需重启本应用；优先级低于此处手动录入，两者都配置时以手动录入为准。适合多机批量部署 / 不想在配置文件留存 key 的场景。
                </p>
              )}
              {keyStatus && (
                <p className="mt-1 text-xs">
                  {keyStatus.manual_invalid ? (
                    <span className="text-red-500">手动录入格式非法（需 64 位 hex），已回退下一级来源；</span>
                  ) : null}
                  {keyStatus.resolved_valid ? (
                    <span className="text-slate-400">
                      当前生效：{KEY_SOURCE_LABEL[keyStatus.resolved_source] ?? keyStatus.resolved_source}
                      {' '}
                      <code className="text-[11px]">{keyStatus.resolved_key_masked}</code>
                      （加密模式，加密失败自动降级明文重发）
                    </span>
                  ) : (
                    <span className="text-slate-400">
                      当前走明文通道（未配置 key）；「自动获取」、手动录入或环境变量 TRAE_AGENT_BASE_KEY 均可切换加密模式
                    </span>
                  )}
                </p>
              )}
            </div>
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          <h3 className="mb-1 font-medium">签到行为</h3>
          <p className="mb-3 text-xs text-slate-400">批量签到时的默认跳过策略与重试参数，对所有签到入口生效。</p>
          <div className="space-y-3 text-sm">
            <label className="flex items-center gap-2">
              <input
                type="checkbox"
                checked={form.checkin_skip_checked}
                onChange={(e) => update('checkin_skip_checked', e.target.checked)}
              />
              默认跳过今日已签账号
            </label>
            <label className="flex items-center gap-2">
              <input
                type="checkbox"
                checked={form.checkin_skip_expired}
                onChange={(e) => update('checkin_skip_expired', e.target.checked)}
              />
              默认跳过 JWT 过期账号
            </label>
            <div>
              <label className="label">失败重试次数（签到失败后的重试次数）</label>
              <input
                type="number"
                value={form.retry}
                onChange={(e) => update('retry', Math.min(5, Math.max(0, Number(e.target.value) || 0)))}
                className="input w-24"
                min={0}
                max={5}
              />
            </div>
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          <h3 className="mb-1 font-medium">{platform === 'windows' ? '6 层设备标识重置' : '设备标识重置（mac 5 层）'}</h3>
          <p className="mb-3 text-xs text-slate-500">
            {platform === 'windows'
              ? '一次性重置 Trae 应用的全部设备标识层：① machineid ② storage.json telemetry ③ storage.json aha.device ④ TinyStorage ⑤ 注册表 MachineGuid ⑥ webview 追踪数据。用于账号隔离与防关联，执行前请先关闭对应应用。'
              : '一次性重置 Trae 应用的设备标识层：① machineid ② storage.json telemetry ③ storage.json aha.device ④ TinyStorage ⑤ webview 追踪数据（mac 无注册表 MachineGuid 层，自动跳过）。用于账号隔离与防关联，执行前请先关闭对应应用。'}
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <button
              onClick={() => setConfirmResetDevice(true)}
              disabled={deviceResetActive}
              className="btn-outline"
            >
              <Fingerprint size={15} /> {deviceResetActive ? '重置中…' : platform === 'windows' ? '执行 6 层重置' : '执行重置（mac 5 层）'}
            </button>
            {deviceResetActive && (
              <span className="text-xs text-amber-500 animate-pulse">正在执行，请勿关闭应用…</span>
            )}
          </div>
          {deviceResetProgress.length > 0 && (
            <pre className="mt-3 max-h-40 overflow-auto whitespace-pre-wrap rounded-lg bg-slate-50 p-3 text-xs dark:bg-zinc-950">
              {deviceResetProgress.join('\n')}
            </pre>
          )}
        </section>

        {/* 右列：任务配置（JWT 定时续期 + 每日定时签到） */}
        <section className="card p-4">
          <div className="mb-3 flex items-center gap-2">
            <ListChecks size={16} className="text-emerald-500" />
            <h2 className="font-medium">任务配置</h2>
          </div>

          {/* JWT Token 定时调度续期（issue #27）：应用内调度器，无需管理员权限 */}
          <h3 className="mb-1 flex items-center gap-1.5 font-medium">
            JWT Token 定时续期
            <label className="ml-auto flex cursor-pointer items-center gap-1.5 text-xs font-normal text-slate-500">
              <input
                type="checkbox"
                checked={form.jwt_renew_enabled}
                onChange={(e) => update('jwt_renew_enabled', e.target.checked)}
              />
              启用
            </label>
          </h3>
          <p className="mb-3 text-xs text-slate-400">
            应用运行期间每 6 小时自动检查续期临期账号（加密调度提升瞬态失败自愈能力；
            惰性判定：JWT 剩余 &le;48h 或 refresh_token 临期才真正刷新，减少与 TRAE IDE 的双端互踢）。
            无 refresh_token 的账号自动跳过；刷新失败 30 分钟后自动重试。
          </p>
          <div className="flex items-center gap-2">
            <label className="label !mb-0">调度节奏</label>
            <span className="text-xs text-slate-400">每 6 小时检查一次（是否真正刷新由 JWT 剩余时长自动判定，历史「每日触发时刻」设置已不再生效）</span>
          </div>

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          <h3 className="mb-1 flex items-center gap-1.5 font-medium">
            每日定时签到
            <label className="ml-auto flex cursor-pointer items-center gap-1.5 text-xs font-normal text-slate-500">
              <input
                type="checkbox"
                checked={form.trae_checkin_enabled !== false}
                onChange={(e) => update('trae_checkin_enabled', e.target.checked)}
              />
              启用
            </label>
          </h3>
          <p className="mb-3 text-xs text-slate-400">
            应用内置 Rust 定时调度器：应用运行期间每日到点自动签到（晚于该时刻启动会自动补跑，无需管理员权限），
            触发时刻随底部「保存设置」生效。
            {platform === 'windows'
              ? '下方可注册 Windows 计划任务作为兜底，注册时间复用同一时刻，在应用未启动时直接运行签到（注册/删除需要管理员权限）。'
              : 'macOS 无系统级计划任务注册，配合「开机自启 + 静默签到」即可覆盖每日定时签到。'}
            关闭「启用」后，应用内调度停止签到
            {platform === 'windows' ? '；已注册的 Windows 计划任务也会停止（计划任务到点自动跳过，零网络请求）' : ''}。
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <label className="label !mb-0">每日触发时刻</label>
            <div className="relative flex items-center">
              <Clock size={15} className="pointer-events-none absolute left-2.5 text-slate-400" />
              <input
                type="time"
                aria-label="每日签到时刻"
                value={form.trae_checkin_hhmm}
                onChange={(e) => update('trae_checkin_hhmm', e.target.value || '09:00')}
                disabled={form.trae_checkin_random === true || form.trae_checkin_enabled === false}
                title={
                  form.trae_checkin_random === true
                    ? '随机签到开启期间固定时刻不生效'
                    : form.trae_checkin_enabled === false
                      ? '每日定时签到已关闭，启用后可配置触发时刻'
                      : undefined
                }
                className="input h-9 !w-32 pl-8 text-sm"
              />
            </div>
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
                ? `已关闭：应用内调度不再执行 Trae 每日签到${platform === 'windows' ? '；已注册的 Windows 计划任务同样停用（到点自动跳过，零网络请求）' : ''}`
                : form.trae_checkin_random
                  ? '开启：每天为每个账号规划随机签到时刻（白天为主，账号 ≥5 固定 1 个晚间），固定时刻不生效'
                  : `每天 ${form.trae_checkin_hhmm || '09:00'} 执行（应用关闭期间不执行）`}
            </span>
          </div>
          <div className="mt-2 flex flex-wrap items-center gap-2">
            <label className="label !mb-0">账号间隔</label>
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
              className="input h-9 !w-24 text-sm"
            />
            <span className="text-xs text-slate-400">
              秒（多账号串行签到的间隔，默认 3 秒防频控，0 = 关闭）
            </span>
          </div>
          <div className={`mt-3 flex flex-wrap items-center gap-2 ${platform !== 'windows' ? 'hidden' : ''}`}>
            <button onClick={register} disabled={busyTask} className="btn-outline">
              <Calendar size={15} /> {busyTask ? '注册中…' : '注册任务'}
            </button>
            <button onClick={query} disabled={querying} className="btn-outline">
              <Search size={15} /> {querying ? '查询中…' : '查询'}
            </button>
            <button onClick={() => setConfirmUnregister(true)} disabled={busyTask} className="btn-danger">
              <Trash2 size={15} /> {busyTask ? '删除中…' : '取消'}
            </button>
          </div>
          {platform === 'windows' && taskInfo && (
            <pre
              className={`mt-3 overflow-auto whitespace-pre-wrap rounded-lg p-3 text-xs ${
                taskInfo.startsWith('❌')
                  ? 'max-h-80 border border-rose-200 bg-rose-50 text-rose-700 dark:border-rose-800 dark:bg-rose-900/20 dark:text-rose-300'
                  : 'max-h-40 bg-slate-50 dark:bg-zinc-950'
              }`}
            >
              {taskInfo}
            </pre>
          )}

          <div className="my-4 border-t border-slate-100 dark:border-zinc-800" />

          {/* 积分数据同步：应用内置调度器（模式/时刻随底部「保存设置」生效） */}
          <h3 className="mb-1 font-medium">积分数据同步</h3>
          <p className="mb-3 text-xs text-slate-400">
            应用运行期间按所选模式自动拉取账号积分并刷新看板（含积分快照、到期数据与消耗明细）；无账号时静默跳过，
            失败 30 分钟后自动重试。模式与时刻随底部「保存设置」生效。
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <label className="label !mb-0">同步模式</label>
            <select
              className="input h-9 !w-32 text-sm"
              value={form.trae_credits_sync_mode}
              onChange={(e) => update('trae_credits_sync_mode', e.target.value)}
            >
              <option value="every_hours">每N小时</option>
              <option value="daily">每日定时</option>
              <option value="hourly">每小时</option>
              <option value="off">关闭</option>
            </select>
            {form.trae_credits_sync_mode === 'every_hours' && (
              <>
                <input
                  type="number"
                  min={1}
                  max={24}
                  value={form.trae_credits_sync_hours}
                  onChange={(e) => update('trae_credits_sync_hours', e.target.value)}
                  onBlur={(e) => {
                    // 手输可绕过 min/max（0/负数/超 24），失焦时归一到 1-24（与后端 clamp 口径一致）；
                    // onChange 保留原始输入（清空为合法中间态），仅失焦时落归一值
                    const n = Math.min(24, Math.max(1, Math.round(Number(e.target.value) || 2)));
                    update('trae_credits_sync_hours', String(n));
                  }}
                  className="input h-9 !w-20 text-sm"
                />
                <span className="text-xs text-slate-400">
                  小时（1-24）；距上次成功同步满 {form.trae_credits_sync_hours || '2'} 小时自动执行一次（含积分快照与消耗/会话明细）
                </span>
              </>
            )}
            {form.trae_credits_sync_mode === 'daily' && (
              <>
                <div className="relative flex items-center">
                  <Clock size={15} className="pointer-events-none absolute left-2.5 text-slate-400" />
                  <input
                    type="time"
                    value={form.trae_credits_sync_hhmm}
                    onChange={(e) => update('trae_credits_sync_hhmm', e.target.value || '23:40')}
                    className="input h-9 !w-32 pl-8 text-sm"
                  />
                </div>
                <span className="text-xs text-slate-400">
                  每天 {form.trae_credits_sync_hhmm || '23:40'} 执行（应用关闭期间不执行）
                </span>
              </>
            )}
            {form.trae_credits_sync_mode === 'hourly' && (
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
          <button onClick={save} disabled={saving} className="btn-primary">
            <Save size={15} /> {saving ? '保存中…' : '保存设置'}
          </button>
        </div>
      )}

      {/* 确认删除计划任务 */}
      <Modal
        open={confirmUnregister}
        onClose={() => setConfirmUnregister(false)}
        title="确认删除计划任务"
        footer={
          <>
            <button className="btn-outline" onClick={() => setConfirmUnregister(false)}>取消</button>
            <button className="btn-danger" onClick={() => void unregister()}>确认删除</button>
          </>
        }
      >
        <div className="flex items-start gap-3">
          <AlertTriangle size={20} className="mt-0.5 shrink-0 text-amber-500" />
          <div>
            <p>确认删除「AIWorkAssistant_DailyCheckin」计划任务？</p>
            <p className="mt-2 text-xs text-slate-400">删除后将不再自动执行每日签到。</p>
          </div>
        </div>
      </Modal>

      {/* 确认执行设备标识重置 */}
      <Modal
        open={confirmResetDevice}
        onClose={() => setConfirmResetDevice(false)}
        title={platform === 'windows' ? '确认执行 6 层设备标识重置' : '确认执行设备标识重置（mac 5 层）'}
        footer={
          <>
            <button className="btn-outline" onClick={() => setConfirmResetDevice(false)}>取消</button>
            <button className="btn-primary" onClick={() => void handleResetDeviceIds()}>确认重置</button>
          </>
        }
      >
        <div className="flex items-start gap-3">
          <AlertTriangle size={20} className="mt-0.5 shrink-0 text-amber-500" />
          <div>
            <p>
              将重置 <span className="font-semibold">Trae（Trae CN）</span> 的以下全部设备标识层：
            </p>
            <ul className="mt-2 space-y-0.5 text-xs text-slate-400">
              <li>① machineid</li>
              <li>② storage.json telemetry</li>
              <li>③ storage.json aha.device</li>
              <li>④ TinyStorage</li>
              {/* ⑤ MachineGuid 为 Windows 注册表层（mac 自动跳过该层，不误导；
                  mac 侧第 5 层编号顺延为 ⑤，与标题「mac 5 层」计数一致） */}
              {platform === 'windows' && <li>⑤ 注册表 MachineGuid</li>}
              <li>{platform === 'windows' ? '⑥' : '⑤'} webview 追踪数据</li>
            </ul>
            <p className="mt-2 text-xs text-amber-500">建议先关闭 TRAE 再执行。</p>
          </div>
        </div>
      </Modal>
    </div>
  );
}
