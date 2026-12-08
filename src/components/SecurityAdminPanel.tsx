import { useEffect, useState } from 'react';
import { Save, ShieldCheck, KeyRound, Globe } from 'lucide-react';
import { useAppStore } from '../store';
import { withMinDelay } from '../lib/delay';
import { copyText } from '../lib/clipboard';
import { api } from '../lib/tauri';
import { Modal } from './ui';
import type { IpAllowlistConfig, AdminTokenView, Settings } from '../types';

/**
 * 安全与管理面板（系统设置弹框 · 安全与管理 Tab）：
 * 全局性配置——管理员令牌、IP 允许列表。
 * 通知渠道已并入「系统设置」Tab（Trae / Buddy 全平台共用）；
 * 两块均为独立 kv / 即时生效，各自保存，不参与其他表单的保存流程。
 */
export default function SecurityAdminPanel() {
  const toast = useAppStore((s) => s.pushToast);

  // ---- 管理员令牌（T12b）----
  const [tokens, setTokens] = useState<AdminTokenView[] | null>(null);
  const [tokenLabel, setTokenLabel] = useState('');
  const [tokenBusy, setTokenBusy] = useState(false);
  const [newTokenPlain, setNewTokenPlain] = useState<string | null>(null);
  // 吊销确认（审查 F2.1）：吊销即刻断开持有者全部会话，属「删除类」危险操作需二次确认
  const [revokeTarget, setRevokeTarget] = useState<AdminTokenView | null>(null);

  const loadTokens = () => {
    api.adminTokens
      .list()
      .then(setTokens)
      .catch(() => setTokens(null));
  };
  useEffect(() => {
    loadTokens();
  }, []);

  const createToken = async () => {
    if (!tokenLabel.trim()) {
      toast('error', '请填写备注名称');
      return;
    }
    setTokenBusy(true);
    try {
      const entry = await withMinDelay(api.adminTokens.create(tokenLabel.trim()));
      setTokenLabel('');
      setNewTokenPlain(entry.token);
      loadTokens();
      toast('success', '令牌已创建，请立即复制保存');
    } catch (e) {
      toast('error', e instanceof Error ? e.message : '创建失败');
    } finally {
      setTokenBusy(false);
    }
  };

  const revokeToken = async (id: string) => {
    setTokenBusy(true);
    try {
      await withMinDelay(api.adminTokens.revoke(id));
      loadTokens();
      toast('success', '令牌已吊销，该令牌会话即刻失效');
    } catch (e) {
      toast('error', e instanceof Error ? e.message : '吊销失败');
    } finally {
      setTokenBusy(false);
    }
  };

  const copyNewToken = async () => {
    if (!newTokenPlain) return;
    const ok = await copyText(newTokenPlain);
    toast(ok ? 'success' : 'error', ok ? '已复制到剪贴板' : '复制失败，请手动选择复制');
  };

  // ---- IP 允许列表（T12a）----
  const [ipForm, setIpForm] = useState<IpAllowlistConfig | null>(null);
  const [ipSaving, setIpSaving] = useState(false);
  const [ipCidrsText, setIpCidrsText] = useState('');

  useEffect(() => {
    api.ipAllowlist
      .getConfig()
      .then((c) => {
        setIpForm(c);
        setIpCidrsText(c.cidrs.join('\n'));
      })
      .catch(() => setIpForm(null));
  }, []);

  const saveIpAllowlist = async () => {
    if (!ipForm) return;
    // 文本域按行/逗号拆分，trim + 去空（服务端还会去重并逐条校验）
    const cidrs = ipCidrsText
      .split(/[\n,]/)
      .map((s) => s.trim())
      .filter(Boolean);
    setIpSaving(true);
    try {
      const saved = await withMinDelay(api.ipAllowlist.setConfig({ ...ipForm, cidrs }));
      setIpForm(saved);
      setIpCidrsText(saved.cidrs.join('\n'));
      toast('success', 'IP 允许列表已保存并即时生效');
    } catch (e) {
      toast('error', e instanceof Error ? e.message : 'IP 允许列表保存失败');
    } finally {
      setIpSaving(false);
    }
  };

  // ---- WebUI 免令牌访问（settings.web_auth_disabled）----
  const [webAuthOff, setWebAuthOff] = useState(false);
  const [webAuthSaving, setWebAuthSaving] = useState(false);

  useEffect(() => {
    api.misc
      .settingsGet()
      .then((s: Settings) => setWebAuthOff(s.web_auth_disabled))
      .catch(() => setWebAuthOff(false));
  }, []);

  // 免令牌开启确认（审查 F2.3）：公网部署误触即放开管理面；恢复令牌登录无需确认
  const [webAuthConfirm, setWebAuthConfirm] = useState(false);

  const requestToggleWebAuth = () => {
    if (!webAuthOff) {
      setWebAuthConfirm(true);
      return;
    }
    void toggleWebAuth();
  };

  const toggleWebAuth = async () => {
    setWebAuthSaving(true);
    try {
      const next = !webAuthOff;
      // settings_set 为真 patch 合并语义：只发本键（第三轮审查 M：原全量展开
      // settingsGet 基底存在 TOCTOU 回滚面——窗口内其他通道写入的键被旧值覆盖）
      await withMinDelay(api.misc.settingsSet({ web_auth_disabled: next }));
      setWebAuthOff(next);
      toast('success', next ? '已开启免令牌访问，刷新页面即可免登录' : '已恢复令牌登录，未登录设备需重新认证');
    } catch (e) {
      toast('error', e instanceof Error ? e.message : '保存失败');
    } finally {
      setWebAuthSaving(false);
    }
  };

  return (
    <div className="flex flex-col gap-4 text-sm">
      {/* 管理员令牌：操作即时生效 */}
      {tokens && (
        <section className="card p-4">
          <div className="mb-1 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <KeyRound size={16} className="text-brand-500" />
              <h3 className="font-medium">管理员令牌</h3>
            </div>
            <div className="flex items-center gap-2">
              <input
                value={tokenLabel}
                onChange={(e) => setTokenLabel(e.target.value)}
                placeholder="备注名称（如：运维同事）"
                className="input w-48"
              />
              <button onClick={createToken} disabled={tokenBusy} className="btn-primary">
                <KeyRound size={15} /> 创建
              </button>
            </div>
          </div>
          <p className="mb-3 text-xs text-slate-400">
            主 token（环境变量 AIWORK_ADMIN_TOKEN / conf/admin_token）始终有效且不可吊销；
            以下为可分发的附加令牌，持有者可用其登录管理面，吊销后即刻失效。
          </p>
          {newTokenPlain && (
            <div className="mb-3 flex flex-wrap items-center gap-2 rounded-lg border border-amber-300 bg-amber-50 p-3 dark:border-amber-700 dark:bg-amber-900/20">
              <span className="text-xs font-medium text-amber-600 dark:text-amber-400">新令牌（仅此一次展示）：</span>
              <code className="min-w-0 flex-1 break-all font-mono text-xs">{newTokenPlain}</code>
              <button onClick={copyNewToken} className="btn-outline text-xs">
                复制
              </button>
              <button onClick={() => setNewTokenPlain(null)} className="btn-outline text-xs">
                我已保存
              </button>
            </div>
          )}
          {tokens.length === 0 ? (
            <div className="text-sm text-slate-400">暂无附加令牌</div>
          ) : (
            <div className="space-y-2">
              {tokens.map((t) => (
                <div
                  key={t.id}
                  className="flex flex-wrap items-center gap-3 rounded-lg bg-slate-50 px-3 py-2 text-sm dark:bg-zinc-900"
                >
                  <span className="font-medium">{t.label}</span>
                  <code className="font-mono text-xs text-slate-500">{t.token_masked}</code>
                  <span className="text-xs text-slate-400">
                    {new Date(t.created_at).toLocaleString()}
                  </span>
                  <button
                    onClick={() => setRevokeTarget(t)}
                    disabled={tokenBusy}
                    className="btn-outline ml-auto text-xs text-red-500"
                  >
                    吊销
                  </button>
                </div>
              ))}
            </div>
          )}
        </section>
      )}

      {/* WebUI 免令牌访问：设置项即时保存生效 */}
      <section className="card p-4">
        <div className="mb-1 flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Globe size={16} className="text-brand-500" />
            <h3 className="font-medium">WebUI 免令牌访问</h3>
          </div>
          <button onClick={requestToggleWebAuth} disabled={webAuthSaving} className="btn-primary">
            <Save size={15} /> {webAuthSaving ? '保存中…' : webAuthOff ? '恢复令牌登录' : '开启免令牌'}
          </button>
        </div>
        <p className="text-xs text-slate-400">
          开启后浏览器打开 WebUI 无需输入令牌，直接进入主界面（保存后即时生效，无需重启）。
          仅建议在受信任的内网使用；公网部署请保持关闭，否则任何访问者都可操作账号与签到。
        </p>
        <label className="mt-3 flex items-center gap-2">
          <input
            type="checkbox"
            checked={webAuthOff}
            onChange={requestToggleWebAuth}
            disabled={webAuthSaving}
          />
          免令牌访问{webAuthOff ? '（已开启）' : '（已关闭）'}
        </label>
      </section>

      {/* 吊销令牌二次确认（审查 F2.1） */}
      <Modal
        open={revokeTarget != null}
        onClose={() => setRevokeTarget(null)}
        title="吊销管理员令牌"
        footer={
          <>
            <button className="btn-outline" onClick={() => setRevokeTarget(null)}>取消</button>
            <button
              className="btn-primary !bg-rose-600 hover:!bg-rose-500"
              disabled={tokenBusy}
              onClick={async () => {
                const target = revokeTarget;
                setRevokeTarget(null);
                if (target) await revokeToken(target.id);
              }}
            >
              确认吊销
            </button>
          </>
        }
      >
        <div className="text-sm">
          确认吊销令牌「{revokeTarget?.label}」（{revokeTarget?.token_masked}）？
          持有该令牌的设备/同事将即刻失去管理面访问，需重新创建令牌分发。
        </div>
      </Modal>

      {/* 开启免令牌访问二次确认（审查 F2.3） */}
      <Modal
        open={webAuthConfirm}
        onClose={() => setWebAuthConfirm(false)}
        title="开启免令牌访问"
        footer={
          <>
            <button className="btn-outline" onClick={() => setWebAuthConfirm(false)}>取消</button>
            <button
              className="btn-primary"
              disabled={webAuthSaving}
              onClick={async () => {
                setWebAuthConfirm(false);
                await toggleWebAuth();
              }}
            >
              确认开启
            </button>
          </>
        }
      >
        <div className="text-sm">
          开启后任何能访问本服务的人无需令牌即可操作账号、签到与网关配置。
          仅建议在受信任的内网使用；公网部署请保持关闭并配合 IP 允许列表。
        </div>
      </Modal>

      {/* IP 允许列表：独立配置即时保存 */}
      {ipForm && (
        <section className="card p-4">
          <div className="mb-1 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <ShieldCheck size={16} className="text-brand-500" />
              <h3 className="font-medium">IP 允许列表</h3>
            </div>
            <button onClick={saveIpAllowlist} disabled={ipSaving} className="btn-primary">
              <Save size={15} /> {ipSaving ? '保存中…' : '保存'}
            </button>
          </div>
          <p className="mb-3 text-xs text-slate-400">
            启用后仅允许列表内 IP 访问网关与管理面（/health 探活除外），保存后立即生效——
            请确保当前访问 IP 已在列表内。回环地址（127.0.0.1 / ::1）始终放行，防止自锁。
          </p>
          <div className="grid gap-4 text-sm md:grid-cols-2">
            <div className="space-y-3">
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={ipForm.enabled}
                  onChange={(e) => setIpForm({ ...ipForm, enabled: e.target.checked })}
                />
                启用 IP 允许列表（总开关；列表为空时同样放行）
              </label>
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={ipForm.trust_proxy}
                  onChange={(e) => setIpForm({ ...ipForm, trust_proxy: e.target.checked })}
                />
                位于反向代理之后（取 X-Real-IP / X-Forwarded-For）
              </label>
              <p className="text-xs text-slate-400">
                直连部署请保持关闭，否则客户端可伪造头绕过限制。
              </p>
            </div>
            <div>
              <label className="label">允许的 CIDR / IP（每行一个）</label>
              <textarea
                value={ipCidrsText}
                onChange={(e) => setIpCidrsText(e.target.value)}
                rows={5}
                placeholder={'192.168.1.0/24\n10.0.0.5\n2001:db8::/32'}
                className="input w-full font-mono text-xs"
              />
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
