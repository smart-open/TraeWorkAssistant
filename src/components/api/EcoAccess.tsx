/**
 * 全局 API 管理 · 生态接入（统一版，unified-api-gateway-design §5.2/§7）
 * 只注册统一网关条目：沿用 Trae 侧注册调用与 provider id（aiwork-gateway-*，
 * side='trae'），Claude Code 与 Codex 各注册一次；默认模型取网关设置。
 * 历史 Buddy 条目（aiwork-wb-gateway-*）不主动删除，提示可手动清理。
 */
import { useEffect, useState } from 'react';
import { Plug, Terminal } from 'lucide-react';
import { api } from '../../lib/tauri';
import { withMinDelay } from '../../lib/delay';
import type { CcSwitchStatus, GatewaySettings } from '../../types';

export default function EcoAccess() {
  const [ccBusy, setCcBusy] = useState<'claude' | 'codex' | null>(null);
  const [ecoNote, setEcoNote] = useState('');
  const [gwModel, setGwModel] = useState<string | undefined>(undefined);
  const [gwPort, setGwPort] = useState<number | undefined>(undefined);
  const [ccStatus, setCcStatus] = useState<CcSwitchStatus | null>(null);

  const refreshStatus = () => {
    api.apiServer
      .ccSwitchStatus()
      .then((s) => setCcStatus(s))
      .catch(() => setCcStatus(null));
  };

  // 默认模型取网关设置（§7：与统一网关条目语义一致）；读取失败时不传，后端回退内置默认
  useEffect(() => {
    api.apiServer
      .gatewaySettingsGet()
      .then((gw: GatewaySettings) => {
        setGwModel(gw.default_model);
        setGwPort(gw.port);
      })
      .catch(() => {
        /* 后端回退默认模型 */
      });
    refreshStatus(); // CC Switch 安装/注册状态（ccswitch_status）
  }, []);

  const registerCcSwitch = async (appType: 'claude' | 'codex') => {
    if (ccBusy) return;
    setCcBusy(appType);
    setEcoNote('');
    try {
      const msg = await withMinDelay(
        api.apiServer.ccSwitchRegister(appType, 'trae', undefined, gwModel),
      );
      setEcoNote(`✓ ${msg}`);
      refreshStatus(); // 注册成功后刷新条目状态
    } catch (e) {
      setEcoNote(`✗ CC Switch 注册失败：${String(e).slice(0, 160)}`);
    } finally {
      setCcBusy(null);
    }
  };

  return (
    <div className="card p-4">
      <div className="mb-2 flex items-center gap-2">
        <Plug size={16} className="text-emerald-500" />
        <span className="text-sm font-medium text-slate-800 dark:text-zinc-100">生态接入</span>
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <button
          className="btn-outline flex items-center gap-1 !py-1.5 text-xs"
          onClick={() => void registerCcSwitch('claude')}
          disabled={ccBusy !== null}
          title="把统一网关 Anthropic 端点（/v1/messages）注册进 CC Switch（统一条目「AI Work 助手网关」），由 CC Switch 负责切换"
        >
          {ccBusy === 'claude' ? '注册中…' : '注册到 CC Switch（Claude Code）'}
        </button>
        <button
          className="btn-outline flex items-center gap-1 !py-1.5 text-xs"
          onClick={() => void registerCcSwitch('codex')}
          disabled={ccBusy !== null}
          title="把统一网关 Responses 端点（/v1/responses）注册进 CC Switch（统一条目「AI Work 助手网关」），由 CC Switch 负责切换"
        >
          {ccBusy === 'codex' ? '注册中…' : '注册到 CC Switch（Codex）'}
        </button>
      </div>
      {ccStatus && (
        <p className="mt-2 text-[11px] text-slate-400 dark:text-zinc-500">
          CC Switch：{ccStatus.installed ? '已安装' : '未检测到（~/.cc-switch/cc-switch.db 不存在）'}
          ；Claude 条目 {ccStatus.claudeRegistered ? '已注册' : '未注册'}，Codex 条目{' '}
          {ccStatus.codexRegistered ? '已注册' : '未注册'}
        </p>
      )}
      {ecoNote && (
        <p className="mt-2 break-all text-[11px] leading-4 text-slate-500 dark:text-zinc-400">
          {ecoNote}
        </p>
      )}
      <p className="mt-2 text-[11px] text-slate-400 dark:text-zinc-500">
        统一注册单条目「AI Work 助手网关」（默认模型 {gwModel ?? 'glm-5.3'}）：CC Switch
        注册会先整库备份至 ~/.cc-switch/backups/，仅写入本网关条目、不改其它 provider；
        写入后需重启 CC Switch 生效。历史 Buddy 条目（aiwork-wb-gateway-*）不再使用，可手动在
        CC Switch 中清理。
      </p>

      {/* F-38 DSH 引导（backlog 建议排序第 1，issue #273）：DSH（DeepSeek CLI harness）
          以 deepseek-* 等 Buddy 池专属模型为主力，新用户常因 WB 上游未启用/池内无健康
          账号而 400/503——引导卡片给出接入前提与排障入口，不做自研桥接 */}
      <div className="mt-4 rounded-lg border border-slate-200 bg-slate-50/70 p-3 dark:border-zinc-700 dark:bg-zinc-800/40">
        <div className="mb-1.5 flex items-center gap-1.5">
          <Terminal size={14} className="text-sky-500" />
          <span className="text-xs font-medium text-slate-700 dark:text-zinc-200">
            DSH 接入引导（DeepSeek CLI）
          </span>
          <a
            href="https://github.com/dingminhua/dsh-connect-trae"
            target="_blank"
            rel="noreferrer"
            className="ml-auto text-[11px] text-sky-600 hover:underline dark:text-sky-400"
          >
            dingminhua/dsh-connect-trae ↗
          </a>
        </div>
        <ol className="list-decimal space-y-1 pl-5 text-[11px] leading-4 text-slate-500 dark:text-zinc-400">
          <li>
            路径 A · 直连 Trae 模型：安装 dsh-connect-trae（按其 README：装即用，把 Trae
            模型接入 DSH，支持多账号切换与 Work/通用积分只读面板），无需本网关
          </li>
          <li>
            路径 B · 网关接入（deepseek 等多池模型）：在 DSH 的 provider 配置中填本网关：
            接口地址 <code>http://127.0.0.1:{gwPort ?? 7864}/v1</code>（以「接口配置」页
            为准）、API Key 用「API Keys 管理」签发的 Key、模型选 deepseek-v4-flash /
            deepseek-v4-pro 等
          </li>
          <li>
            路径 B 前提（仅网关方式需要）：deepseek 系模型由 Buddy 池提供——请先到
            「Buddy · 资源调度」页勾选「启用 WB 上游」并将 Buddy 账号入池（否则会报
            wb_upstream_disabled 或 no healthy account）
          </li>
        </ol>
        <p className="mt-1.5 text-[11px] text-slate-400 dark:text-zinc-500">
          报错排障（路径 B）：wb_upstream_disabled = WB 上游开关未开；no healthy account =
          池内账号全冷却/积分耗尽/未入池——按「API 请求日志」中的 hint 归因处理。
          同族参考：corrinehu/dsh-workbuddy-connect（Buddy 版 shim）。
        </p>
      </div>
    </div>
  );
}
