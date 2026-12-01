import { useEffect, useRef } from 'react';
import TitleBar from './components/TitleBar';
import Sidebar from './components/Sidebar';
import TopBar from './components/TopBar';
import Toaster from './components/Toaster';
import { useAppStore } from './store';
import { api } from './lib/tauri';
import { resolveTheme } from './lib/themes';
import Dashboard from './pages/Dashboard';
import Accounts from './pages/Accounts';
import Checkin from './pages/Checkin';
import Logs from './pages/Logs';
import Settings from './pages/Settings';
import ApiService from './pages/ApiService';
import DoubaoOverview from './pages/doubao/DoubaoOverview';
import DoubaoAccounts from './pages/doubao/DoubaoAccounts';
import DoubaoCheckin from './pages/doubao/DoubaoCheckin';
import DoubaoQuotaDashboard from './pages/doubao/DoubaoQuotaDashboard';
import DoubaoSettings from './pages/doubao/DoubaoSettings';
import BuddyOverview from './pages/buddy/BuddyOverview';
import BuddyAccounts from './pages/buddy/BuddyAccounts';
import BuddyCheckin from './pages/buddy/BuddyCheckin';
// 积分看板（credits-dashboard-plan.md；平台拆分）：同一组件按 platform 渲染
// Trae 页（credits 视图）、Buddy 页（buddy-credits 视图）、Qoder 页（qoder-credits 视图，替换旧 QoderCredits.tsx）
import CreditsDashboard from './pages/dashboard/Dashboard';
import BuddyApiService from './pages/buddy/BuddyApiService';
import BuddySettings from './pages/buddy/BuddySettings';
import QoderOverview from './pages/qoder/QoderOverview';
import QoderAccounts from './pages/qoder/QoderAccounts';
import QoderCheckin from './pages/qoder/QoderCheckin';
import QoderApiService from './pages/qoder/QoderApiService';
import QoderSettings from './pages/qoder/QoderSettings';
import CodeArtsOverview from './pages/codearts/CodeArtsOverview';
import CodeArtsAccounts from './pages/codearts/CodeArtsAccounts';
import CodeArtsCheckin from './pages/codearts/CodeArtsCheckin';
import CodeArtsApiService from './pages/codearts/CodeArtsApiService';
import CodeArtsSettings from './pages/codearts/CodeArtsSettings';
import BuddyAiOverview from './pages/buddyai/BuddyAiOverview';
import BuddyAiAccounts from './pages/buddyai/BuddyAiAccounts';
import BuddyAiCheckin from './pages/buddyai/BuddyAiCheckin';
import BuddyAiCredits from './pages/buddyai/BuddyAiCredits';
import BuddyAiApiService from './pages/buddyai/BuddyAiApiService';
import BuddyAiSettings from './pages/buddyai/BuddyAiSettings';
import ApiManagerModal from './components/api/ApiManagerModal';
import TraeWorkMigrationGuide from './components/TraeWorkMigrationGuide';

function renderView(view: string) {
  switch (view) {
    case 'dashboard':
      return <Dashboard />;
    case 'accounts':
      return <Accounts />;
    case 'checkin':
      return <Checkin />;
    case 'credits':
      // key 强制按平台重挂载：两视图共用同一组件类型，缺 key 时 React 复用实例仅更新 props，
      // 挂载数据加载 useEffect 不重跑，切换平台后另一平台数据全空
      return <CreditsDashboard key="trae" platform="trae" />;
    case 'logs':
      return <Logs />;
    case 'api-service':
      return <ApiService />;
    case 'settings':
      return <Settings />;
    case 'doubao-overview':
      return <DoubaoOverview />;
    case 'doubao-accounts':
      return <DoubaoAccounts />;
    case 'doubao-checkin':
      return <DoubaoCheckin />;
    case 'doubao-quota':
      return <DoubaoQuotaDashboard />;
    case 'doubao-settings':
      return <DoubaoSettings />;
    case 'buddy-overview':
      return <BuddyOverview />;
    case 'buddy-accounts':
      return <BuddyAccounts />;
    case 'buddy-checkin':
      return <BuddyCheckin />;
    case 'buddy-credits':
      return <CreditsDashboard key="buddy" platform="buddy" />;
    case 'buddy-api-service':
      return <BuddyApiService />;
    case 'buddy-settings':
      return <BuddySettings />;
    case 'qoder-overview':
      return <QoderOverview />;
    case 'qoder-accounts':
      return <QoderAccounts />;
    case 'qoder-checkin':
      return <QoderCheckin />;
    case 'qoder-credits':
      return <CreditsDashboard key="qoder" platform="qoder" />;
    case 'qoder-api-service':
      return <QoderApiService key="qoder-api-service" />;
    case 'qoder-settings':
      return <QoderSettings />;
    case 'codearts-overview':
      return <CodeArtsOverview />;
    case 'codearts-credits':
      return <CreditsDashboard key="codearts" platform="codearts" />;
    case 'codearts-accounts':
      return <CodeArtsAccounts />;
    case 'codearts-checkin':
      return <CodeArtsCheckin />;
    case 'codearts-api-service':
      return <CodeArtsApiService key="codearts-api-service" />;
    case 'codearts-settings':
      return <CodeArtsSettings />;
    case 'buddyai-overview':
      return <BuddyAiOverview />;
    case 'buddyai-accounts':
      return <BuddyAiAccounts />;
    case 'buddyai-checkin':
      return <BuddyAiCheckin />;
    case 'buddyai-credits':
      return <BuddyAiCredits />;
    case 'buddyai-api-service':
      return <BuddyAiApiService />;
    case 'buddyai-settings':
      return <BuddyAiSettings />;
    default:
      return <Dashboard />;
  }
}

export default function App() {
  const view = useAppStore((s) => s.view);
  const setView = useAppStore((s) => s.setView);
  const init = useAppStore((s) => s.init);
  const ready = useAppStore((s) => s.ready);
  const settings = useAppStore((s) => s.settings);

  useEffect(() => {
    void init().catch((err) => {
      console.error('初始化失败:', err);
    });
  }, [init]);

  useEffect(() => {
    const mq = window.matchMedia('(prefers-color-scheme: dark)');
    const apply = () => {
      const theme = useAppStore.getState().settings?.theme;
      const t = resolveTheme(theme, mq.matches);
      document.documentElement.classList.toggle('dark', t.dark);
      document.documentElement.dataset.theme = t.id;
    };
    apply();
    mq.addEventListener('change', apply);
    return () => mq.removeEventListener('change', apply);
  }, [settings?.theme]);

  // F-86（issue #175）：静默自动更新——开关开启时每 2 小时后台检查一轮，
  // 空闲（网关无在途请求）时自动下载安装并重启；关闭即停表。错误仅落 console
  //（编排命令网络失败归 error action，不抛 Promise rejection 打扰用户）
  const needManualNotifiedRef = useRef('');
  useEffect(() => {
    if (!settings?.auto_update_silent) return;
    const tick = () => {
      api.updater
        .autoTick()
        .then((r) => {
          if (r.action === 'error') console.warn('[auto-update]', r.detail);
          else if (r.action === 'need_manual') {
            // macOS：dmg 无免确认安装通道，自动路径止于检查——同版本仅提示一次
            //（detail 含版本号做去重键），不打扰但保证新版本可感知
            if (needManualNotifiedRef.current !== r.detail) {
              needManualNotifiedRef.current = r.detail;
              useAppStore.getState().pushToast('info', r.detail);
            }
          }
        })
        .catch((e) => console.warn('[auto-update] tick 失败:', e));
    };
    // 审查修复（L）：挂载后 30s 延迟首查（纯 setInterval 首查要等 2h，短会话
    // 永远不触发检查），避让启动期初始化 IO；之后每 2h 一轮
    const first = window.setTimeout(tick, 30_000);
    const id = window.setInterval(tick, 2 * 60 * 60 * 1000);
    return () => {
      window.clearTimeout(first);
      window.clearInterval(id);
    };
  }, [settings?.auto_update_silent]);

  if (!ready) {
    return (
      <div className="flex h-full items-center justify-center bg-slate-100 dark:bg-zinc-950">
        <div className="flex flex-col items-center gap-3">
          <div className="h-8 w-8 animate-spin rounded-full border-3 border-zinc-400 border-t-transparent" />
          <span className="text-sm text-slate-500">正在加载…</span>
        </div>
      </div>
    );
  }

  return (
    <div className="flex h-full flex-col bg-slate-100 text-slate-800 dark:bg-zinc-950 dark:text-zinc-100">
      <TitleBar />
      {/* issue #152：横向滚动容器。视口 < --app-min-width 时内容行整体滚动，不再挤压布局 */}
      <div className="min-h-0 flex-1 overflow-x-auto">
        <div className="flex h-full min-w-[var(--app-min-width)]">
          <Sidebar view={view} onNav={setView} />
          <main className="relative flex min-w-0 flex-1 flex-col">
            <TopBar />
            <div className="relative min-h-0 flex-1 overflow-auto p-5">{renderView(view)}</div>
          </main>
        </div>
      </div>
      <Toaster />
      {/* 全局 API 管理弹窗（任意 activeApp 视图均可打开，unified-api-gateway-design §5.2） */}
      <ApiManagerModal />
      {/* Trae 双应用合并升级引导（首启有迁移报告时弹出，关闭落标记后不再展示） */}
      <TraeWorkMigrationGuide />
    </div>
  );
}
