import { useEffect, useState } from 'react';
import { Snowflake } from 'lucide-react';
import { Badge } from '../../components/ui';
import { fmtModelName } from '../../components/api/PoolHealthBadges';

const COOLDOWN_LABELS: Record<string, string> = {
  PlanLimit: '套餐限额',
  SoftRate: '限流',
  SessionDead: '登录已失效',
  NotFound: '接口异常',
  Server: '服务端错误',
  Client: '客户端错误',
  BusinessError: '业务错误',
  DeviceSigned: '设备已签',
  AuthRejected: '认证被拒',
  // issue #178：PoolStatusBadge 透传池内 reason 值域（ErrKind::as_str 之外还有
  // 熔断/积分耗尽两个专用 reason），缺键会显示英文原文
  consecutive_errors: '连续错误熔断',
};

/** SessionDead（JWT 被服务端吊销）的恢复指引：重登 → 保存登录态 → 续期捕获新凭证 */
const SESSION_DEAD_GUIDE =
  '该账号的登录已失效（JWT 被服务端吊销，常见于账号在别处重新登录或触发风控）。' +
  '恢复步骤：在 TRAE 中重新登录该账号 → 点击「保存当前登录态」保留新登录 → ' +
  '开启代理后点击右侧「续期 JWT」重新捕获凭证（新凭证捕获成功会自动解除失效标记），签到即可恢复。';

/** AuthRejected（服务端拒绝认证，issue #128）的恢复指引 */
const AUTH_REJECTED_GUIDE =
  '该账号的登录凭证被 Trae 服务端拒绝认证（服务端侧认证失败，与工具版本升级无关，自动重试无法恢复）。' +
  '临时方案：在「账号管理」对该账号重新执行一次 OAuth 登录，新凭证生效后签到自动恢复。';

export function CooldownBadge({
  type,
  until,
  model,
  extra,
  title,
}: {
  type: string;
  until: number | null;
  /** 模型级冷却（账号×模型表）：给出模型名时以模型名为主文案，分类降级到 title */
  model?: string;
  /** 同账号还有多少条模型级冷却（+N） */
  extra?: string;
  /** 覆盖默认 title（模型级冷却需要列出全部受限模型） */
  title?: string;
}) {
  const label = model ? fmtModelName(model) : (COOLDOWN_LABELS[type] ?? type);
  // SessionDead=JWT 吊销（永久）；AuthRejected=服务端拒绝认证（issue #128，永久，需重走 OAuth）
  const isPermanent = type === 'SessionDead' || type === 'AuthRejected';
  const guide =
    type === 'SessionDead' ? SESSION_DEAD_GUIDE : type === 'AuthRejected' ? AUTH_REJECTED_GUIDE : undefined;
  // 动态倒计时（issue #178）：冷却中每秒跳字。429 限流默认仅 60s，静态渲染
  // 会停在「1m」误导用户；<1h 用秒级精度（Xm Ys / Xs），≥1h 沿用 Xh Ym 粗粒度
  const [, setTick] = useState(0);
  const secs = !isPermanent && until ? until - Math.floor(Date.now() / 1000) : 0;
  const ticking = secs > 0;
  useEffect(() => {
    if (!ticking) return;
    const t = setInterval(() => setTick((n) => n + 1), 1000);
    return () => clearInterval(t);
  }, [ticking]);
  let remaining = '';
  if (ticking) {
    const h = Math.floor(secs / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = secs % 60;
    remaining = h > 0 ? `${h}h${m}m` : m > 0 ? `${m}m${String(s).padStart(2, '0')}s` : `${s}s`;
  }
  // 模型级冷却的默认 title：明确「只挡这一个模型」，避免用户误以为整号被限
  const tip =
    title ??
    guide ??
    (model ? `模型级冷却（只挡该模型 ${model}）：${COOLDOWN_LABELS[type] ?? type}` : undefined);
  return (
    <Badge tone={isPermanent ? 'red' : 'amber'} title={tip}>
      <Snowflake size={12} /> {label}
      {remaining && ` ${remaining}`}
      {extra && <span className="ml-1 opacity-70">{extra}</span>}
    </Badge>
  );
}
