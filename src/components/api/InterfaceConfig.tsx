/**
 * 全局 API 管理 · 接口配置（unified-api-gateway-design §5.2/§5.3）
 * 网关设置经 gateway_settings_get/set 读写（Phase 1 §8.1，SQLite 化后落 kv api_gateway_settings）；
 * 端口改动下次启动 API 服务后生效；含使用方式与配置示例。
 * issue #26 全局模型白名单：白名单非空 = 仅放行名单内模型（/v1/models 过滤 + 推理端点准入），
 * 空 = 不限；编辑弹框为三源全量多选，管理端目录（unifiedModels）不过滤白名单。
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { Copy, Globe, ListFilter, Pencil, Save, Search, X } from 'lucide-react';
import { api } from '../../lib/tauri';
import { withMinDelay } from '../../lib/delay';
import { copyText } from '../../lib/clipboard';
import { getVisiblePoolText, isPoolVisible } from '../../lib/appVisibility';
import { useAppStore } from '../../store';
import { Badge, Modal } from '../ui';
import { buildClientExamples, CLIENT_EXAMPLE_TABS } from './clientExamples';
import type { ClientExampleKey } from './clientExamples';
import type { GatewaySettings, LanIfaceIp, UnifiedModel } from '../../types';

/** 与后端 canonical_id 一致：trim + 小写（§3.3 #1） */
const canonical = (id: string) => id.trim().toLowerCase();

/** 来源池徽章配色（与 API Keys 管理的池徽标一致）；应用已隐藏的池置灰标注「已隐藏」（管理界面可见，数据保留生效） */
function PoolBadges({ pools }: { pools: string[] }) {
  const settings = useAppStore((s) => s.settings);
  return (
    <>
      {pools.map((p) => {
        const label =
          p === 'trae' ? 'Trae' : p === 'buddy' ? 'Buddy' : p === 'buddy-ai' ? 'BuddyAi' : p === 'qoder' ? 'Qoder' : p === 'codearts' ? 'CodeArts' : p === 'dumate' ? 'DuMate' : '自定义';
        if (!isPoolVisible(settings, p)) {
          return (
            <Badge
              key={p}
              tone="slate"
              className="opacity-60"
              title="该池对应应用已在系统设置中隐藏（配置保留生效）"
            >
              {label}（已隐藏）
            </Badge>
          );
        }
        return (
          <Badge
            key={p}
            tone={p === 'trae' ? 'blue' : p === 'buddy' ? 'violet' : p === 'buddy-ai' ? 'cyan' : p === 'qoder' ? 'green' : p === 'codearts' ? 'cyan' : p === 'dumate' ? 'blue' : 'amber'}
          >
            {label}
          </Badge>
        );
      })}
    </>
  );
}

export default function InterfaceConfig() {
  const toast = useAppStore((s) => s.pushToast);
  const settings = useAppStore((s) => s.settings);
  const [gw, setGw] = useState<GatewaySettings | null>(null);
  const [port, setPort] = useState(7864);
  const [host, setHost] = useState('127.0.0.1');
  const [model, setModel] = useState('glm-5.3');
  const [models, setModels] = useState<UnifiedModel[]>([]);
  const [modelsLoaded, setModelsLoaded] = useState(false);
  const [saving, setSaving] = useState(false);
  // F-83：客户端配置示例 Tab（issue #174）与复制成功态（记录 Tab 键，2 秒复位）
  const [exampleTab, setExampleTab] = useState<ClientExampleKey>('openai');
  const [copiedTab, setCopiedTab] = useState<ClientExampleKey | null>(null);
  // D-15：复制成功态复位定时器句柄（重复点击重置、卸载清理，防卸载后 setState 泄漏）
  const copiedTabTimerRef = useRef<number | null>(null);

  // 卸载时清理复位定时器（StrictMode 下卸载重建亦安全）
  useEffect(
    () => () => {
      if (copiedTabTimerRef.current !== null) window.clearTimeout(copiedTabTimerRef.current);
    },
    [],
  );
  // 局域网网卡 IPv4（issue #34：网关 0.0.0.0 监听后的接入地址展示）
  const [lanIps, setLanIps] = useState<LanIfaceIp[]>([]);

  // ---- issue #26 模型白名单 ----
  const [whitelist, setWhitelist] = useState<string[]>([]);
  const [savingWl, setSavingWl] = useState(false);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState<Set<string>>(new Set());
  const [draftEnabled, setDraftEnabled] = useState(false);
  const [wlSearch, setWlSearch] = useState('');

  useEffect(() => {
    api.apiServer
      .gatewaySettingsGet()
      .then((s) => {
        setGw(s);
        setPort(s.port);
        setHost(s.host || '127.0.0.1');
        setModel(s.default_model);
      })
      .catch(() => {
        /* 保留默认值 */
      });
    api.apiServer
      .lanIfaceIps()
      .then(setLanIps)
      .catch(() => {
        /* 保留空列表（展示回退「仅本机可访问」） */
      });
    api.apiServer
      .unifiedModels()
      .then(setModels)
      .catch(() => {
        /* 保留空列表 */
      })
      .finally(() => setModelsLoaded(true));
    api.apiServer
      .modelWhitelistGet()
      .then(setWhitelist)
      .catch(() => {
        /* 保留空名单（= 不限） */
      });
  }, []);

  const save = async () => {
    const p = Math.floor(port);
    if (!Number.isFinite(p) || p < 1 || p > 65535) {
      toast('error', '端口需为 1-65535 的整数');
      return;
    }
    setSaving(true);
    try {
      // 后端会规范化（空模型名回退默认值），前端展示以返回值为准（§5.3）；
      // patch 合并语义：仅显式修改的字段（端口/监听地址/默认模型）覆盖现值
      const next = await withMinDelay(
        api.apiServer.gatewaySettingsSet({
          port: p,
          host: host.trim(),
          default_model: model.trim(),
        }),
      );
      setGw(next);
      setPort(next.port);
      setHost(next.host || '127.0.0.1');
      setModel(next.default_model);
      toast('success', '网关设置已保存；端口改动将在下次启动 API 服务后生效');
    } catch (e) {
      toast('error', `保存失败：${String(e).slice(0, 120)}`);
    } finally {
      setSaving(false);
    }
  };

  /** 白名单保存（后端归一/去重，返回值为准）；空列表 = 关闭（不限） */
  const saveWhitelist = async (list: string[]) => {
    setSavingWl(true);
    try {
      const next = await withMinDelay(api.apiServer.modelWhitelistSet(list));
      setWhitelist(next);
      toast('success', next.length ? `白名单已保存（${next.length} 个模型）` : '白名单已关闭（不限模型）');
      return true;
    } catch (e) {
      toast('error', `白名单保存失败：${String(e).slice(0, 120)}`);
      return false;
    } finally {
      setSavingWl(false);
    }
  };

  const openEditing = () => {
    setDraft(new Set(whitelist));
    setDraftEnabled(whitelist.length > 0);
    setWlSearch('');
    setEditing(true);
  };

  const saveEditing = async () => {
    if (draftEnabled && draft.size === 0) {
      toast('error', '启用白名单时至少选择 1 个模型');
      return;
    }
    const ok = await saveWhitelist(draftEnabled ? [...draft] : []);
    if (ok) setEditing(false);
  };

  const toggleDraft = (c: string) => {
    setDraft((prev) => {
      const next = new Set(prev);
      if (next.has(c)) next.delete(c);
      else next.add(c);
      return next;
    });
  };

  /** F-83：复制当前客户端 Tab 的配置片段（issue #174，copiedTab 2 秒复位防重复点击误觉） */
  const copyClientExample = async (key: ClientExampleKey) => {
    const p = gw?.port ?? 7864;
    const m = gw?.default_model ?? 'glm-5.3';
    const example = buildClientExamples(p, m, lanIps)[key];
    if (await copyText(example)) {
      setCopiedTab(key);
      toast('success', '配置示例已复制到剪贴板');
      // 重复点击先清旧定时器再起新的，句柄留存供卸载清理
      if (copiedTabTimerRef.current !== null) window.clearTimeout(copiedTabTimerRef.current);
      copiedTabTimerRef.current = window.setTimeout(() => setCopiedTab((cur) => (cur === key ? null : cur)), 2000);
    } else {
      toast('error', '复制失败');
    }
  };

  // 应用可见性联动：默认模型下拉只列出「任一来源池可见且未被 L1 禁用」的模型（隐藏池/
  // issue #145 已禁源模型不出现在选项中——选中将得到必失败的 cURL 示例；但已保存的
  // 默认模型经占位兜底保留可选，仍按原配置生效）
  const visibleModels = useMemo(
    () =>
      models.filter((m) =>
        m.sources.some((s) => isPoolVisible(settings, s.pool) && !s.disabled),
      ),
    [models, settings],
  );

  // 默认模型不在可见目录中时（如目录尚未聚合 / 模型仅由已隐藏池服务），前置占位避免显示错位
  const modelOptions =
    visibleModels.some((m) => m.id === model) || !model
      ? visibleModels
      : [{ id: model, display: model, rate: null, efforts: [], max_mode: false, context_length: null, max_tokens: null, supports_image: null, manual: false, sources: [] }, ...visibleModels];

  // 说明文案随「应用显示」联动（隐藏池不再出现在目录说明中）
  const visiblePoolText = useMemo(() => getVisiblePoolText(settings), [settings]);

  // 网关 host 环回判定（按已保存设置）：环回（127.0.0.1/localhost/::1）时局域网接入
  // 仅展示「仅本机可访问」提示；非环回才列出各网卡 IP（审查 G1：原写死 0.0.0.0 与实际不符）
  const gwHost = gw?.host || '127.0.0.1';
  const gwLoopback = gwHost === '127.0.0.1' || gwHost === 'localhost' || gwHost === '::1';

  // ---- 白名单派生数据 ----
  const catalogByCanonical = new Map(models.map((m) => [canonical(m.id), m]));
  const wlEnabled = whitelist.length > 0;
  // 已失效判定须以目录加载完成为前提：加载中/失败时 catalogByCanonical 为空，
  // 会把全部条目误标失效（「清除失效」将误清所有勾选）
  const draftStale = modelsLoaded ? [...draft].filter((c) => !catalogByCanonical.has(c)) : [];
  const searchLc = wlSearch.trim().toLowerCase();
  const catalogList = models.filter(
    (m) =>
      !searchLc ||
      m.id.toLowerCase().includes(searchLc) ||
      m.display.toLowerCase().includes(searchLc) ||
      m.vendor.toLowerCase().includes(searchLc),
  );

  return (
    <div className="card p-4">
      <div className="mb-3 flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Globe size={16} className="text-brand-500" />
          <h3 className="text-sm font-semibold text-slate-800 dark:text-zinc-100">接口配置</h3>
        </div>
        {/* 保存配置置于右上角（2026-10-02 评审：原在表单底部，长表单需滚动到底才能保存） */}
        <button
          className="btn-secondary flex items-center gap-2"
          onClick={() => void save()}
          disabled={saving}
          title="保存端口 / 监听地址 / 默认模型 / 模型白名单"
        >
          <Save size={15} />
          {saving ? '保存中…' : '保存配置'}
        </button>
      </div>

      <div className="space-y-4">
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <label className="mb-1 block text-xs font-medium text-slate-500 dark:text-zinc-400">
              监听端口
            </label>
            <input
              type="number"
              className="input"
              value={port}
              onChange={(e) => setPort(parseInt(e.target.value) || 0)}
            />
            <p className="mt-1 text-xs text-slate-400">改动将在下次启动 API 服务后生效</p>
          </div>
          <div>
            <label className="mb-1 block text-xs font-medium text-slate-500 dark:text-zinc-400">
              监听地址
            </label>
            <input
              type="text"
              className="input font-mono"
              value={host}
              onChange={(e) => setHost(e.target.value)}
              placeholder="127.0.0.1"
            />
            <p className="mt-1 text-xs text-slate-400">
              默认仅本机 127.0.0.1 可访问；如需局域网设备访问可设为 0.0.0.0，此时必须启用 API Key
            </p>
          </div>
          <div>
            <label className="mb-1 block text-xs font-medium text-slate-500 dark:text-zinc-400">
              默认模型
            </label>
            <select
              className="input"
              value={model}
              onChange={(e) => setModel(e.target.value)}
            >
              {modelOptions.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.display || m.id}
                  {m.rate != null ? `（${m.rate.toFixed(2)}x）` : ''}
                </option>
              ))}
            </select>
            <p className="mt-1 text-xs text-slate-400">
              统一目录（{visiblePoolText || '无可见应用'}聚合）；用于 CC Switch 注册与未指定 model 的请求
            </p>
            {modelsLoaded && gw?.default_model &&
              // 复审修复：仅「目录中存在但仅由隐藏池服务」才提示；目录中不存在的
              // 存量默认模型走上方占位选项兜底，不误报为隐藏池专属
              models.some((m) => m.id === gw.default_model) &&
              !visibleModels.some((m) => m.id === gw.default_model) ? (
              <p className="mt-1 text-xs text-amber-600 dark:text-amber-400">
                当前默认模型仅由已隐藏应用的资源池服务，仍按原配置生效；如需更换请在上方重新选择。
              </p>
            ) : null}
          </div>
        </div>

        {/* issue #26 模型白名单 */}
        <div className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700/60">
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <ListFilter size={14} className={wlEnabled ? 'text-amber-500' : 'text-slate-400'} />
              <span className="text-xs font-medium text-slate-600 dark:text-zinc-300">模型白名单</span>
              {wlEnabled ? (
                <Badge tone="amber">已启用 · {whitelist.length} 个</Badge>
              ) : (
                <Badge tone="slate">未启用 · 不限</Badge>
              )}
            </div>
            <button
              className="btn-ghost flex items-center gap-1 !p-1 text-xs"
              onClick={openEditing}
              disabled={savingWl}
              title="编辑白名单"
            >
              <Pencil size={12} />
              编辑
            </button>
          </div>
          {wlEnabled ? (
            <div className="mt-2 flex flex-wrap items-center gap-1.5">
              {whitelist.map((c) => (
                <span
                  key={c}
                  className="flex items-center gap-1 rounded-full bg-amber-100 px-2 py-0.5 text-[11px] text-amber-700 dark:bg-amber-500/15 dark:text-amber-300"
                >
                  {c}
                  <button
                    className="opacity-60 hover:opacity-100"
                    disabled={savingWl}
                    onClick={() => void saveWhitelist(whitelist.filter((w) => w !== c))}
                    aria-label={`移除 ${c}`}
                  >
                    <X size={11} />
                  </button>
                </span>
              ))}
            </div>
          ) : (
            <p className="mt-1.5 text-xs text-slate-400">
              未启用：目录内全部模型均可访问。启用后 /v1/models 与推理端点仅放行名单内模型（自定义模型同受管辖）。
            </p>
          )}
        </div>

        <div className="rounded-lg bg-slate-50 p-3 text-xs text-slate-500 dark:bg-zinc-800/50 dark:text-zinc-400">
          <div className="mb-2 flex items-center justify-between">
            <p className="font-medium">使用方式 & 配置示例</p>
          </div>
          <div className="space-y-1.5">
            <div>
              <span className="text-slate-400">接口地址：</span>
              <code className="break-all text-[11px]">http://127.0.0.1:{gw?.port ?? 7864}/v1</code>
            </div>
            <div>
              <span className="text-slate-400">局域网接入：</span>
              {gwLoopback ? (
                <code className="text-[11px]">
                  当前仅本机可访问（监听 {gwHost}）；如需局域网访问请修改上方监听地址为 0.0.0.0 并启用 API Key
                </code>
              ) : (
                <>
                  <code className="block text-[11px]">
                    当前监听 {gwHost}，局域网内设备可通过下列地址访问；出于安全要求已强制启用 API Key 鉴权
                  </code>
                  {lanIps.length ? (
                    lanIps.map((e) => (
                      <code
                        key={e.ip}
                        className="block break-all text-[11px]"
                        title={`网卡：${e.name}`}
                      >
                        http://{e.ip}:{gw?.port ?? 7864}/v1（{e.name}）
                      </code>
                    ))
                  ) : (
                    <code className="text-[11px]">未检测到局域网地址（已排除回环/虚拟网卡）</code>
                  )}
                </>
              )}
            </div>
            <div>
              <span className="text-slate-400">API Key：</span>
              <code className="text-[11px]">在「API Keys 管理」中创建并复制（网关共享）</code>
            </div>
            <div>
              <span className="text-slate-400">默认模型：</span>
              <code className="text-[11px]">{gw?.default_model ?? '—'}</code>
            </div>
            <div className="pt-1">
              <span className="text-slate-400">其他端点：</span>
            </div>
            <code className="block break-all text-[11px]">
              POST http://127.0.0.1:{gw?.port ?? 7864}/v1/messages（Anthropic 兼容，x-api-key 鉴权）
            </code>
            <code className="block break-all text-[11px]">
              GET http://127.0.0.1:{gw?.port ?? 7864}/v1/models（统一模型目录）
            </code>
            <code className="block break-all text-[11px]">
              GET http://127.0.0.1:{gw?.port ?? 7864}/health
            </code>
            <div className="border-t border-slate-200 pt-1.5 dark:border-zinc-700/60">
              <span className="text-slate-400">模型档位：</span>
              <code className="text-[11px]">
                reasoning_effort（OpenAI）/ thinking（Anthropic），统一六档 minimal/low/medium/high/xhigh/max，按池自动映射；Trae 未实证模型显式请求时填充默认映射
              </code>
            </div>
            <div>
              <span className="text-slate-400">Max Mode：</span>
              <code className="text-[11px]">
                支持模型（Max 列 ✓）ID 加 -max 后缀启用 1M 上下文，如 glm-5.3-max；qwen3.8-max 需写 qwen3.8-max-max
              </code>
            </div>
          </div>

          {/* F-83（issue #174）：客户端配置示例 Tab——每个客户端「复制即可用」，含真实端口与 Key 占位 */}
          <div className="mt-3 border-t border-slate-200 pt-2.5 dark:border-zinc-700/60">
            <div className="mb-2 flex flex-wrap items-center gap-1">
              {CLIENT_EXAMPLE_TABS.map((t) => (
                <button
                  key={t.key}
                  className={`rounded-md px-2.5 py-1 text-[11px] font-medium transition-colors ${
                    exampleTab === t.key
                      ? 'bg-white text-zinc-900 shadow-sm dark:bg-zinc-800 dark:text-zinc-100'
                      : 'text-slate-500 hover:text-slate-700 dark:text-zinc-400 dark:hover:text-zinc-200'
                  }`}
                  onClick={() => setExampleTab(t.key)}
                >
                  {t.label}
                </button>
              ))}
              <button
                className="btn-ghost ml-auto flex items-center gap-1 !p-1 text-xs"
                onClick={() => void copyClientExample(exampleTab)}
                title={`复制 ${CLIENT_EXAMPLE_TABS.find((t) => t.key === exampleTab)?.label ?? ''} 配置片段`}
              >
                <Copy size={12} />
                {copiedTab === exampleTab ? '已复制' : '复制'}
              </button>
            </div>
            <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-all rounded-md border border-slate-200 bg-white p-2.5 font-mono text-[11px] leading-relaxed text-slate-600 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-300">
              {buildClientExamples(gw?.port ?? 7864, gw?.default_model ?? 'glm-5.3', lanIps)[exampleTab]}
            </pre>
            <p className="mt-1.5 text-[11px] text-slate-400">
              片段中的 &lt;API Key&gt; 请替换为「API Keys 管理」中创建的完整 Key（ck_ 前缀）；模型 ID 可换成统一目录内任一模型。
            </p>
          </div>
        </div>
      </div>

      {/* 白名单编辑弹框：三源全量多选 + 来源徽章 + 搜索 + 已失效清除 */}
      <Modal
        open={editing}
        onClose={() => setEditing(false)}
        title="编辑模型白名单"
        size="lg"
        bodyClass="max-h-[calc(100vh-560px)] min-h-[240px] overflow-y-auto"
      >
        <div className="space-y-3">
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              className="accent-amber-500"
              checked={draftEnabled}
              onChange={(e) => setDraftEnabled(e.target.checked)}
            />
            <span className="text-xs font-medium text-slate-700 dark:text-zinc-200">启用白名单</span>
            <span className="text-xs text-slate-400">关闭 = 目录内全部模型均可访问</span>
          </label>

          <div className="relative">
            <Search size={13} className="absolute left-2.5 top-1/2 -translate-y-1/2 text-slate-400" />
            <input
              className="input !py-1.5 pl-7 text-xs"
              placeholder="搜索模型 ID / 名称 / 供应商"
              value={wlSearch}
              onChange={(e) => setWlSearch(e.target.value)}
              disabled={!draftEnabled}
            />
          </div>

          <div className="max-h-72 overflow-y-auto rounded-lg border border-slate-200 dark:border-zinc-700/60">
            {catalogList.length === 0 && (
              <p className="p-3 text-xs text-slate-400">目录为空或无匹配项；可先在目录页同步官网模型。</p>
            )}
            {catalogList.map((m) => {
              const c = canonical(m.id);
              const checked = draft.has(c);
              return (
                <label
                  key={m.id}
                  className={`flex cursor-pointer items-center gap-2 border-b border-slate-100 px-3 py-2 text-xs last:border-b-0 dark:border-zinc-800 ${
                    checked ? 'bg-amber-50/60 dark:bg-amber-500/5' : ''
                  } ${!draftEnabled ? 'cursor-not-allowed opacity-50' : ''}`}
                >
                  <input
                    type="checkbox"
                    className="accent-amber-500"
                    checked={checked}
                    disabled={!draftEnabled}
                    onChange={() => toggleDraft(c)}
                  />
                  <span className="min-w-0 flex-1 truncate font-medium text-slate-700 dark:text-zinc-200">
                    {m.display || m.id}
                    {m.display !== m.id && (
                      <span className="ml-1.5 font-normal text-slate-400">{m.id}</span>
                    )}
                  </span>
                  <PoolBadges pools={m.sources.map((s) => s.pool)} />
                  {m.rate != null && (
                    <span className="tabular-nums text-slate-400">{m.rate.toFixed(2)}x</span>
                  )}
                </label>
              );
            })}
          </div>

          {draftEnabled && draftStale.length > 0 && (
            <div className="rounded-lg border border-rose-200 bg-rose-50/60 p-2 text-xs dark:border-rose-500/30 dark:bg-rose-500/5">
              <div className="mb-1 flex items-center justify-between">
                <span className="font-medium text-rose-600 dark:text-rose-300">
                  已失效（目录中不存在，仍会按名单拒绝）
                </span>
                <button
                  className="btn-ghost !p-1 text-xs text-rose-500"
                  onClick={() => setDraft((prev) => new Set([...prev].filter((c) => catalogByCanonical.has(c))))}
                >
                  清除失效
                </button>
              </div>
              <div className="flex flex-wrap gap-1">
                {draftStale.map((c) => (
                  <span
                    key={c}
                    className="flex items-center gap-1 rounded-full bg-rose-100 px-2 py-0.5 text-[11px] text-rose-700 dark:bg-rose-500/15 dark:text-rose-300"
                  >
                    {c}
                    <button className="opacity-60 hover:opacity-100" onClick={() => toggleDraft(c)} aria-label={`移除 ${c}`}>
                      <X size={11} />
                    </button>
                  </span>
                ))}
              </div>
            </div>
          )}

          <div className="flex items-center justify-between">
            <span className="text-xs text-slate-400">
              {draftEnabled ? `已选 ${draft.size} 个模型` : '白名单未启用'}
            </span>
            <div className="flex gap-2">
              <button className="btn-ghost text-xs" onClick={() => setEditing(false)} disabled={savingWl}>
                取消
              </button>
              <button
                className="btn-secondary flex items-center gap-1.5 text-xs"
                onClick={() => void saveEditing()}
                disabled={savingWl}
              >
                <Save size={13} />
                {savingWl ? '保存中…' : '保存'}
              </button>
            </div>
          </div>
        </div>
      </Modal>
    </div>
  );
}
