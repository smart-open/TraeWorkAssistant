/**
 * 全局 API 管理弹窗（unified-api-gateway-design §5.2，Phase 2）
 * Modal（max-w-[76.8rem]，较原 max-w-5xl 整体放大 1/5）+ Tab 分区【概览｜接口配置｜API Keys 管理｜用量统计｜自定义模型｜生态接入】，
 * 默认概览；头部常驻 GatewayHeader（启停 + 指标行），Tab 切换不消失；任意 activeApp 视图均可打开。
 * 概览 Tab 为资源总览 + 调度策略中心；生态接入（CC Switch 注册）独立成 Tab。
 * 豆包视图：概览 Tab 顶部提示「豆包不提供网关资源，以下为 Trae / Buddy / Qoder / BuddyAI / CodeArts 资源池」。
 * 子弹框（子 Key 配置/删除确认）沿用 Modal 组件叠加，z 序高于主弹窗。
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { Modal } from '../ui';
import { useAppStore } from '../../store';
import { getVisiblePoolText } from '../../lib/appVisibility';
import { cn } from '../../lib/cn';
import GatewayHeader from './GatewayHeader';
import InterfaceConfig from './InterfaceConfig';
import ApiKeysManager from './ApiKeysManager';
import CustomModelsPanel from './CustomModelsPanel';
import EcoAccess from './EcoAccess';
import FingerprintSanitizePanel from './FingerprintSanitizePanel';
import ResourceSummary from './ResourceSummary';
import ToolAliasPanel from './ToolAliasPanel';
import UsageStatsPanel from './UsageStatsPanel';

type TabKey = 'overview' | 'config' | 'keys' | 'usage' | 'custom' | 'eco' | 'sanitize' | 'toolalias';

const TABS: { key: TabKey; label: string }[] = [
  { key: 'overview', label: '概览' },
  { key: 'config', label: '接口配置' },
  { key: 'keys', label: 'API Keys 管理' },
  { key: 'usage', label: '用量统计' },
  { key: 'custom', label: '自定义模型' },
  { key: 'eco', label: '生态接入' },
  { key: 'sanitize', label: '指纹清洗' },
  { key: 'toolalias', label: '工具别名' },
];

export default function ApiManagerModal() {
  const open = useAppStore((s) => s.showApiManager);
  const setOpen = useAppStore((s) => s.setShowApiManager);
  const activeApp = useAppStore((s) => s.activeApp);
  const settings = useAppStore((s) => s.settings);
  const [tab, setTab] = useState<TabKey>('overview');
  // 子弹框打开期间屏蔽主弹窗 ESC 关闭：Modal 的 keydown 监听按挂载序触发，
  // 主弹窗 onClose 先执行——此 ref 为 true 时不关主弹窗，仅由子弹框自身 onClose 关闭
  const subOpenRef = useRef(false);

  useEffect(() => {
    if (open) {
      setTab('overview');
      subOpenRef.current = false;
    }
  }, [open]);

  const requestClose = () => {
    if (!subOpenRef.current) setOpen(false);
  };

  // 豆包提示条文案随「应用显示」联动（隐藏池不再列出；四池全隐藏时提示存量配置保留生效）
  const poolText = useMemo(() => getVisiblePoolText(settings), [settings]);

  return (
    <Modal open={open} onClose={requestClose} title="API 管理" widthClass="max-w-[76.8rem]">
      {/* 头部常驻：启停 + 指标行（Tab 切换不消失，§5.2） */}
      <GatewayHeader />

      {/* Tab 栏（突出显示：active 加底色 + 加重字重；按钮等高避免切换跳动） */}
      <div className="mt-4 flex items-center gap-1 border-b border-slate-200 dark:border-zinc-700">
        {TABS.map((t) => (
          <button
            key={t.key}
            onClick={() => setTab(t.key)}
            className={cn(
              '-mb-px rounded-t-md border-b-2 px-4 py-2 text-sm font-medium transition',
              tab === t.key
                ? 'border-brand-500 bg-brand-50/80 font-semibold text-brand-600 dark:bg-brand-500/10 dark:text-brand-400'
                : 'border-transparent text-slate-500 hover:bg-slate-50 hover:text-slate-700 dark:text-zinc-400 dark:hover:bg-zinc-800/60 dark:hover:text-zinc-200',
            )}
          >
            {t.label}
          </button>
        ))}
      </div>

      {/* 豆包视图说明（§5.2：仅概览 Tab 顶部展示；池名随「应用显示」联动） */}
      {activeApp === 'doubao' && tab === 'overview' && (
        <div className="mt-3 flex items-center gap-2 rounded-lg border border-amber-300/70 bg-amber-50/80 px-3 py-2 text-xs text-amber-800 dark:border-amber-700/40 dark:bg-amber-900/10 dark:text-amber-200">
          {poolText
            ? `豆包不提供网关资源，以下为 ${poolText} 资源池`
            : '豆包不提供网关资源；当前无可见应用的资源池（存量配置保留生效）'}
        </div>
      )}

      {/* Tab 内容（固定高度内部滚动，头部与 Tab 栏常驻；切换 Tab 高度不变，接口配置等长内容走内部滚动。
          高度推导：(100vh-330px)*1.2 - 500px = 120vh - 896px） */}
      <div className="mt-3 h-[calc(120vh_-_896px)] min-h-[288px] overflow-y-auto pr-0.5">
        {tab === 'overview' && <ResourceSummary />}
        {tab === 'config' && <InterfaceConfig />}
        {tab === 'keys' && (
          <ApiKeysManager onSubModalChange={(v) => { subOpenRef.current = v; }} />
        )}
        {tab === 'usage' && <UsageStatsPanel />}
        {tab === 'custom' && (
          <CustomModelsPanel onSubModalChange={(v) => { subOpenRef.current = v; }} />
        )}
        {tab === 'eco' && <EcoAccess />}
        {tab === 'sanitize' && <FingerprintSanitizePanel />}
        {tab === 'toolalias' && <ToolAliasPanel />}
      </div>
    </Modal>
  );
}
