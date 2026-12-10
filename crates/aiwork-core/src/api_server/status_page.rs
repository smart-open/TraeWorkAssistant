//! 网关 Web 状态页（`/gw-status`）：单文件内嵌 HTML，浏览器直访
//! `http://<host>:7864/gw-status` 即可查看网关运行状态。
//! 根路径 `/` 保留给管理面（SPA → 登录页），状态页独立成路径。
//!
//! 设计约束：
//! - 无前端构建依赖：HTML/CSS/JS 以常量内嵌本模块，`GET /gw-status` 直接返回，
//!   不引入静态文件服务与资产目录（桌面版数据目录结构保持不变）
//! - 数据源复用既有端点：`/health`（免鉴权，收敏后仅存活布尔，作探活点亮）+
//!   `/status`、`/v1/models`（鉴权语义不变）；页面不新增任何后端路由与数据面
//! - 鉴权策略适配：`/gw-status` 免鉴权（静态页）；`/health` 收敏后不再携带
//!   诊断字段，KPI 汇总改从需鉴权的 `/status` 拉取——无 Key 时探活圆点可亮、
//!   统计卡显示占位提示，账号明细/模型目录仍需 API Key
//! - 移动端适配：KPI 双列网格、表格横向滚动、输入框 16px 防 iOS 聚焦缩放

/// 网关状态页（单文件，无外部资源引用，CSP 友好）
pub const STATUS_PAGE_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>AI Work 助手 · API 网关状态</title>
<style>
:root { color-scheme: dark; --bg:#0f172a; --card:#1e293b; --line:#334155; --fg:#e2e8f0; --mut:#94a3b8; --ok:#34d399; --warn:#fbbf24; --bad:#f87171; --acc:#38bdf8; }
* { box-sizing:border-box; margin:0; }
body { background:var(--bg); color:var(--fg); font:14px/1.6 system-ui,"Segoe UI","Microsoft YaHei",sans-serif; padding:24px; max-width:1080px; margin:0 auto; }
h1 { font-size:20px; margin-bottom:4px; }
.sub { color:var(--mut); font-size:12px; margin-bottom:18px; }
.sub a { color:var(--acc); }
#keybox { display:flex; gap:8px; margin-bottom:8px; align-items:center; }
#keybox input { flex:1; max-width:420px; background:var(--bg); border:1px solid var(--line); border-radius:8px; color:var(--fg); padding:8px 12px; font-size:14px; }
#keybox button { background:var(--acc); border:0; border-radius:8px; color:#082f49; padding:8px 18px; font-size:14px; cursor:pointer; }
#keyerr { display:none; background:rgba(248,113,113,.12); border:1px solid rgba(248,113,113,.4); border-radius:8px; color:var(--bad); font-size:13px; padding:8px 12px; margin-bottom:14px; word-break:break-all; }
.sec { margin-bottom:20px; }
.sec h2 { font-size:13px; color:var(--acc); margin-bottom:10px; letter-spacing:.05em; }
.grid { display:grid; gap:10px; grid-template-columns:repeat(auto-fit,minmax(200px,1fr)); }
.card { background:var(--card); border:1px solid var(--line); border-radius:10px; padding:12px 14px; }
.kpi { font-size:24px; font-weight:600; line-height:1.3; }
.kpi.ok { color:var(--ok); } .kpi.warn { color:var(--warn); } .kpi.bad { color:var(--bad); }
.lbl { color:var(--mut); font-size:12px; margin-top:2px; }
.panel { background:var(--card); border:1px solid var(--line); border-radius:10px; padding:14px 16px; margin-bottom:16px; }
.panel h2 { font-size:14px; margin-bottom:10px; color:var(--acc); }
table { width:100%; border-collapse:collapse; font-size:13px; }
th,td { text-align:left; padding:6px 8px; border-bottom:1px solid var(--line); white-space:nowrap; }
th { color:var(--mut); font-weight:500; }
.scroll { overflow-x:auto; -webkit-overflow-scrolling:touch; }
.tag { display:inline-block; padding:1px 8px; border-radius:99px; font-size:12px; }
.tag.ok { background:rgba(52,211,153,.15); color:var(--ok); }
.tag.cooling { background:rgba(251,191,36,.15); color:var(--warn); }
.tag.bad { background:rgba(248,113,113,.15); color:var(--bad); }
.err { color:var(--bad); font-size:13px; word-break:break-all; }
.mut { color:var(--mut); }
.dot { display:inline-block; width:8px; height:8px; border-radius:99px; margin-right:6px; background:var(--bad); }
.dot.on { background:var(--ok); }
@media (max-width: 640px) {
  body { padding:14px 12px; font-size:13px; }
  h1 { font-size:17px; }
  .sub { font-size:11px; }
  .grid { grid-template-columns:repeat(2,1fr); gap:8px; }
  .kpi { font-size:19px; }
  .card { padding:10px 12px; }
  .panel { padding:10px 12px; }
  th,td { padding:4px 6px; font-size:12px; }
  #keybox { flex-wrap:wrap; }
  #keybox input { max-width:none; flex:1 1 100%; font-size:16px; }
  #keybox button { flex:1 1 100%; padding:10px; }
}
</style>
</head>
<body>
<h1><span class="dot" id="dot"></span>API 网关状态</h1>
<div class="sub">AI Work 助手 · 数据每 5 秒自动刷新 · <a href="/">管理面入口 /</a></div>

<div id="keybox">
  <input id="apikey" type="password" placeholder="填入网关 API Key 查看账号明细 / 模型目录（仅存本机 sessionStorage）">
  <button onclick="loadAll()">加载</button>
</div>
<div id="keyerr"></div>

<section class="sec"><h2>概览</h2><div class="grid" id="kpis-ov"></div></section>
<section class="sec" id="sec-trae" style="display:none"><h2>Trae 池</h2><div class="grid" id="kpis-trae"></div></section>
<section class="sec" id="sec-wb" style="display:none"><h2>Buddy 池</h2><div class="grid" id="kpis-wb"></div></section>
<section class="sec" id="sec-buddyai" style="display:none"><h2>BuddyAI 池</h2><div class="grid" id="kpis-buddyai"></div></section>
<section class="sec" id="sec-qoder" style="display:none"><h2>Qoder 池</h2><div class="grid" id="kpis-qoder"></div></section>
<section class="sec" id="sec-codearts" style="display:none"><h2>CodeArts 池</h2><div class="grid" id="kpis-codearts"></div></section>

<div class="panel" id="sec-err" style="display:none"><h2>最近错误</h2><div class="err" id="lasterr"></div></div>

<div class="panel" id="sec-acc" style="display:none">
  <div id="acc-trae"><h2>Trae 池账号</h2><div class="scroll"><table id="tbl-acc"></table></div></div>
  <div id="acc-wb" style="display:none"><h2 style="margin-top:14px">Buddy 池账号</h2><div class="scroll"><table id="tbl-wb"></table></div></div>
  <div id="acc-buddyai" style="display:none"><h2 style="margin-top:14px">BuddyAI 池账号</h2><div class="scroll"><table id="tbl-buddyai"></table></div></div>
  <div id="acc-qoder" style="display:none"><h2 style="margin-top:14px">Qoder 池账号</h2><div class="scroll"><table id="tbl-qoder"></table></div></div>
  <div id="acc-codearts" style="display:none"><h2 style="margin-top:14px">CodeArts 池账号</h2><div class="scroll"><table id="tbl-codearts"></table></div></div>
</div>

<div class="panel" id="sec-models" style="display:none">
  <h2>模型目录</h2><div class="scroll"><table id="tbl-models"></table></div>
</div>

<script>
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '—').replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));
const key = () => sessionStorage.getItem('gw_key') || '';
const hdr = () => key() ? { 'Authorization': 'Bearer ' + key() } : {};
// 大数缩写：>=1e8 亿、>=1e4 万（token/请求计数友好显示；精确值放卡片 title 悬浮可见）
const fmtN = (n) => {
  if (n == null || isNaN(n)) return '—';
  n = Number(n);
  if (n >= 1e8) return (n / 1e8).toFixed(2) + ' 亿';
  if (n >= 1e4) return (n / 1e4).toFixed(2) + ' 万';
  return String(n);
};
const fmtC = (v) => (v == null ? '—' : Number(v).toFixed(2));
const kpi = (lbl, val, cls='', title='') =>
  `<div class="card"${title !== '' ? ` title="${esc(title)}"` : ''}><div class="kpi ${cls}">${val}</div><div class="lbl">${lbl}</div></div>`;
const tag = (st) => ({available:'ok', ok:'ok'}[st] ? `<span class="tag ok">${esc(st)}</span>`
  : st==='cooling' ? '<span class="tag cooling">cooling</span>'
  : `<span class="tag bad">${esc(st)}</span>`);
// 池分区 KPI 卡（与 wb 块同口径）：可用 / 冷却禁用 / 池总积分（Qoder 无积分余额概念不展示）
const poolKpis = (blk, credits) =>
  kpi('可用账号', `${blk.available ?? 0} / ${blk.total_accounts ?? 0}`, (blk.available ?? 0) > 0 ? 'ok' : 'bad') +
  kpi('冷却 / 禁用', `${blk.cooling ?? 0} / ${blk.disabled ?? 0}`, (blk.cooling ?? 0) + (blk.disabled ?? 0) > 0 ? 'warn' : '') +
  (credits ? kpi('池总积分', fmtC(blk.total_credits)) : '');
// 应用显示（系统设置-应用显示）收敛：hidden 列表类应用默认显示、显式 false 隐藏；
// buddy-ai / codearts 为独立 opt-in 开关（默认隐藏，管理面勾选后才显示）
const visOk = (vis, k) => (k === 'buddy_ai' || k === 'codearts') ? vis[k] === true : vis[k] !== false;

async function j(url) {
  const r = await fetch(url, { headers: hdr() });
  if (r.status === 401) throw Object.assign(new Error('401'), { code: 401 });
  if (!r.ok) throw new Error('HTTP ' + r.status);
  return r.json();
}

function saveKey() { sessionStorage.setItem('gw_key', $('apikey').value.trim()); }

// 鉴权/加载错误显式提示条（之前 401 静默隐藏区块，用户无从知晓 Key 为何无效）
function authMsg(msg) {
  const el = $('keyerr');
  if (msg) { el.textContent = msg; el.style.display = ''; }
  else el.style.display = 'none';
}

async function loadHealth() {
  // 免鉴权探活：/health 收敏后仅存活布尔 + 低敏运维指标（inflight/rss_kib），
  // 仅作圆点点亮；不可达才整页降级
  try {
    await j('/health');
    $('dot').classList.add('on');
  } catch (e) {
    $('dot').classList.remove('on');
    $('kpis-ov').innerHTML = kpi('网关状态', '不可达', 'bad');
    $('sec-trae').style.display = 'none';
    $('sec-wb').style.display = 'none';
    $('sec-buddyai').style.display = 'none';
    $('sec-qoder').style.display = 'none';
    $('sec-codearts').style.display = 'none';
    $('sec-err').style.display = 'none';
    return;
  }
  // 收敏适配：KPI 数据改从需鉴权的 /status 拉（字段超集；summary/wb/tokens_today）
  if (!key()) {
    $('kpis-ov').innerHTML =
      kpi('总请求', '—', '', '填入网关 API Key 查看统计') +
      kpi('今日输入 token', '—', '', '填入网关 API Key 查看统计') +
      kpi('今日输出 token', '—', '', '填入网关 API Key 查看统计');
    $('kpis-trae').innerHTML =
      kpi('可用账号', '—', '', '填入网关 API Key 查看统计') +
      kpi('冷却 / 禁用', '—', '', '填入网关 API Key 查看统计') +
      kpi('通用积分合计', '—', '', '填入网关 API Key 查看统计');
    $('sec-trae').style.display = '';
    $('sec-wb').style.display = 'none';
    $('sec-buddyai').style.display = 'none';
    $('sec-qoder').style.display = 'none';
    $('sec-codearts').style.display = 'none';
    $('sec-err').style.display = 'none';
    return;
  }
  try {
    const s = await j('/status');
    authMsg(null);
    const p = s.summary || {}, w = s.wb || {}, t = s.tokens_today || {},
          b = s.buddy_ai || {}, q = s.qoder || {}, c = s.codearts || {},
          vis = s.app_visibility || {};
    $('kpis-ov').innerHTML =
      kpi('总请求', fmtN(s.total_requests ?? 0), '', s.total_requests ?? 0) +
      kpi('今日输入 token', fmtN(t.prompt ?? 0), '', t.prompt ?? 0) +
      kpi('今日输出 token', fmtN(t.completion ?? 0), '', t.completion ?? 0);
    // 各池分区：池 enabled 开关 + 系统设置-应用显示 共同收敛
    const traeOn = s.trae_enabled !== false && visOk(vis, 'trae');
    $('sec-trae').style.display = traeOn ? '' : 'none';
    if (traeOn) $('kpis-trae').innerHTML =
      kpi('可用账号', `${p.available ?? 0} / ${p.total_accounts ?? 0}`, (p.available ?? 0) > 0 ? 'ok' : 'bad') +
      kpi('冷却 / 禁用', `${p.cooling ?? 0} / ${p.disabled ?? 0}`, (p.cooling ?? 0) + (p.disabled ?? 0) > 0 ? 'warn' : '') +
      kpi('通用积分合计', fmtC(p.total_credits));
    const wbOn = !!w.enabled && visOk(vis, 'buddy');
    $('sec-wb').style.display = wbOn ? '' : 'none';
    if (wbOn) $('kpis-wb').innerHTML = poolKpis(w, true);
    const baiOn = !!b.enabled && visOk(vis, 'buddy_ai');
    $('sec-buddyai').style.display = baiOn ? '' : 'none';
    if (baiOn) $('kpis-buddyai').innerHTML = poolKpis(b, true);
    const qOn = !!q.enabled && visOk(vis, 'qoder');
    $('sec-qoder').style.display = qOn ? '' : 'none';
    if (qOn) $('kpis-qoder').innerHTML = poolKpis(q, false);
    const caOn = !!c.enabled && visOk(vis, 'codearts');
    $('sec-codearts').style.display = caOn ? '' : 'none';
    if (caOn) $('kpis-codearts').innerHTML = poolKpis(c, true);
    $('sec-err').style.display = s.last_error ? '' : 'none';
    if (s.last_error) $('lasterr').textContent = s.last_error;
  } catch (e) {
    if (e.code === 401) {
      authMsg('API Key 校验失败（HTTP 401）：请确认填入的是网关已启用的 API Key（管理面「API Keys」页可创建/查看），而不是管理面登录令牌；Key 被禁用同样返回 401。');
    } else {
      authMsg('统计数据加载失败：' + e.message);
    }
    $('kpis-ov').innerHTML = kpi('总请求', '—') + kpi('今日输入 token', '—') + kpi('今日输出 token', '—');
    $('sec-trae').style.display = 'none';
    $('sec-wb').style.display = 'none';
    $('sec-buddyai').style.display = 'none';
    $('sec-qoder').style.display = 'none';
    $('sec-codearts').style.display = 'none';
    $('sec-err').style.display = 'none';
  }
}

async function loadDetail() {
  if (!key()) {
    authMsg(null);
    $('sec-acc').style.display = 'none';
    $('sec-models').style.display = 'none';
    return;
  }
  try {
    const s = await j('/status');
    authMsg(null);
    const row = (a) => `<tr><td>${esc(a.name)}</td><td>${tag(a.status || (a.disabled ? 'disabled' : a.cooling ? 'cooling' : 'available'))}</td><td>${a.credits ?? '—'}</td><td>${a.inflight ?? 0}</td><td>${a.err_count ?? 0}</td></tr>`;
    const tbl = (list) => `<tr><th>账号</th><th>状态</th><th>积分</th><th>并发</th><th>错误</th></tr>` + (list || []).map(row).join('');
    // 账号明细分区随池 enabled + 应用显示收敛；全隐藏时整个面板收起
    const vis = s.app_visibility || {};
    const accSec = (wrapId, tableId, on, list) => {
      $(wrapId).style.display = on ? '' : 'none';
      if (on) $(tableId).innerHTML = tbl(list);
    };
    const onTrae = s.trae_enabled !== false && visOk(vis, 'trae');
    const onWb = !!s.wb?.enabled && visOk(vis, 'buddy');
    const onBai = !!s.buddy_ai?.enabled && visOk(vis, 'buddy_ai');
    const onQ = !!s.qoder?.enabled && visOk(vis, 'qoder');
    const onCa = !!s.codearts?.enabled && visOk(vis, 'codearts');
    accSec('acc-trae', 'tbl-acc', onTrae, s.accounts);
    accSec('acc-wb', 'tbl-wb', onWb, s.wb?.accounts);
    accSec('acc-buddyai', 'tbl-buddyai', onBai, s.buddy_ai?.accounts);
    accSec('acc-qoder', 'tbl-qoder', onQ, s.qoder?.accounts);
    accSec('acc-codearts', 'tbl-codearts', onCa, s.codearts?.accounts);
    $('sec-acc').style.display = (onTrae || onWb || onBai || onQ || onCa) ? '' : 'none';
    try {
      const m = await j('/v1/models');
      const mr = (x) => `<tr><td>${esc(x.id)}</td><td class="mut">${esc((x.sources || []).map(y => y.pool).join(', '))}</td></tr>`;
      $('tbl-models').innerHTML = '<tr><th>模型</th><th>来源池</th></tr>' + (m.data || []).map(mr).join('');
      $('sec-models').style.display = '';
    } catch (e) { $('sec-models').style.display = 'none'; }
  } catch (e) {
    if (e.code === 401) {
      authMsg('API Key 校验失败（HTTP 401）：请确认填入的是网关已启用的 API Key（管理面「API Keys」页可创建/查看），而不是管理面登录令牌；Key 被禁用同样返回 401。');
      $('sec-acc').style.display = 'none';
      $('sec-models').style.display = 'none';
    } else {
      authMsg('账号明细加载失败：' + e.message);
    }
  }
}

function loadAll() { saveKey(); loadHealth(); loadDetail(); }
// Key 输入框回车即加载（此前仅按钮可触发，输入后直接按回车毫无反馈）
$('apikey').addEventListener('keydown', (e) => { if (e.key === 'Enter') loadAll(); });
loadAll();
setInterval(loadAll, 5000);
</script>
</body>
</html>"#;
