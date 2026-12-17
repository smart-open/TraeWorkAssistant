import { useEffect, useMemo, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import {
  UserPlus,
  RefreshCw,
  LogIn,
  Rocket,
  Timer,
  Coins,
  CalendarCheck,
  Save,
  Pencil,
  Trash2,
  ShieldCheck,
  HelpCircle,
  DatabaseBackup,
  ArchiveRestore,
  Download,
  Tags,
  FolderCog,
  Loader2,
} from 'lucide-react';
import PageHeader from '../../components/PageHeader';
import SwitchProgressPanel from '../../components/SwitchProgressPanel';
import { Badge, Modal } from '../../components/ui';
import { api } from '../../lib/tauri';
import { RENEW_STATUS_LABEL } from '../../lib/doubaoRenewStatus';
import { withMinDelay } from '../../lib/delay';
import { useAppStore } from '../../store';
import { GroupSelect } from '../accounts/GroupSelect';
import { GroupsModal } from '../accounts/GroupsModal';
import { TagChips } from '../accounts/TagSelect';
import { AccountTagsEditModal, TagsModal } from '../accounts/TagsModal';
import type {
  DoubaoAccountView,
  DoubaoChatdataInfo,
  DoubaoQuotaResult,
  DoubaoRenewSummary,
  DoubaoSnapshotMeta,
  GroupView,
  TagView,
} from '../../types';

function fmtSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

type DialogState =
  | { mode: 'save-login' }
  | { mode: 'edit'; userId: string; name: string; note: string }
  | null;

/** 对话数据备份/恢复/导出的确认弹框目标（禁 window.confirm，红线） */
type ChatConfirm = { kind: 'backup' | 'restore' | 'export'; account: DoubaoAccountView } | null;

export default function DoubaoAccounts() {
  const pushToast = useAppStore((s) => s.pushToast);
  const switchTo = useAppStore((s) => s.switchTo);
  const openDoubaoAs = useAppStore((s) => s.openDoubaoAs);
  const saveCurrentLogin = useAppStore((s) => s.saveCurrentLogin);
  const clearSwitchLocks = useAppStore((s) => s.clearSwitchLocks);
  const switchingTo = useAppStore((s) => s.switchingTo);
  const savingLogin = useAppStore((s) => s.savingLogin);
  const proxy = useAppStore((s) => s.proxy);
  const platform = useAppStore((s) => s.platform);
  /** uid 自动探测来源文件提示（后端 commands/doubao.rs::detect_uid_from_public_config 按平台解析 Doubao 数据根） */
  const publicConfigHint =
    platform === 'macos'
      ? '~/Library/Application Support/Doubao/public_config.json'
      : '%APPDATA%\\Doubao\\public_config.json';

  const [accounts, setAccounts] = useState<DoubaoAccountView[]>([]);
  const [snapshotMetas, setSnapshotMetas] = useState<Record<string, DoubaoSnapshotMeta | null>>({});
  const [chatdataInfos, setChatdataInfos] = useState<Record<string, DoubaoChatdataInfo | null>>({});
  // D1/D2 操作进行中的账号（备份/恢复/导出共用一个忙碌标记）
  const [chatBusyFor, setChatBusyFor] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  // 读取失败标记（2026-12 三轮审查 P3）：读失败时不渲染误导性「暂无账号」引导空态
  const [loadFailed, setLoadFailed] = useState(false);
  const [dialog, setDialog] = useState<DialogState>(null);
  const [renewRunning, setRenewRunning] = useState(false);
  const [renewSummary, setRenewSummary] = useState<DoubaoRenewSummary | null>(null);
  const [keepaliveRunning, setKeepaliveRunning] = useState(false);
  // 切换/保存 90s 看门狗（对齐 Accounts/BuddyAccounts，issue #44 遗留项）：
  // done 事件异常缺失时解除按钮互斥并清空 store 进行中状态
  const [lockTimedOut, setLockTimedOut] = useState(false);
  const [keepaliveProgress, setKeepaliveProgress] = useState<string[]>([]);
  // 额度查询：行级忙碌标记（按账号 uid 键控，函数式更新避免连续操作不同账号时互相覆盖忙碌态）
  const [quotaRunningFor, setQuotaRunningFor] = useState<Record<string, boolean>>({});
  const [quotaResult, setQuotaResult] = useState<{ userId: string; result: DoubaoQuotaResult } | null>(null);
  // 每日签到：行级签到忙碌标记（按账号 uid 键控，同上防互踩）
  const [checkinRunningFor, setCheckinRunningFor] = useState<Record<string, boolean>>({});
  // 分组/标签（共享分组体系 shg_*，标签 uid 跨池通用；对齐 Trae/BuddyAI 列表设计）
  const [groups, setGroups] = useState<GroupView[]>([]);
  const [tagDefs, setTagDefs] = useState<TagView[]>([]);
  const [tagMap, setTagMap] = useState<Record<string, string[]>>({});
  const [chipFilter, setChipFilter] = useState('all');
  const [groupOpen, setGroupOpen] = useState(false);
  const [tagsOpen, setTagsOpen] = useState(false);
  const [tagEditTarget, setTagEditTarget] = useState<DoubaoAccountView | null>(null);
  // 保存当前登录态表单
  const [uidInput, setUidInput] = useState('');
  const [nameInput, setNameInput] = useState('');
  // 编辑别名/备注表单
  const [editName, setEditName] = useState('');
  const [editNote, setEditNote] = useState('');
  const [editGroupId, setEditGroupId] = useState<string | null>(null);
  const [editSessionId, setEditSessionId] = useState('');
  const [editSidGuard, setEditSidGuard] = useState('');
  const [editTtwid, setEditTtwid] = useState('');
  const [helpOpen, setHelpOpen] = useState(false);
  // 删除账号确认弹框（禁 window.confirm，红线；原两次 confirm 合并为单次弹框确认）
  const [removeTarget, setRemoveTarget] = useState<string | null>(null);
  const [removing, setRemoving] = useState(false);
  // 对话备份/恢复/导出确认弹框
  const [chatConfirm, setChatConfirm] = useState<ChatConfirm>(null);
  const [chatConfirmBusy, setChatConfirmBusy] = useState(false);
  // 编辑弹框凭证回填：loading 态 + 请求序号守卫（快速切换账号时仅最后一次请求回填）
  const [credLoading, setCredLoading] = useState(false);
  const credReqRef = useRef(0);
  // 凭证读取失败标记：失败时禁止提交，防止把回填失败的空凭证当"清空"上送（后端对空凭证为无条件清空语义）
  const [credLoadFailed, setCredLoadFailed] = useState(false);
  // 列表刷新请求序号守卫：并发触发（挂载/事件/20s 轮询/操作完成）时仅最新一次 reload 落盘，防旧响应覆盖新列表
  const reloadSeqRef = useRef(0);
  // 组件存活标记（仅卸载置 false，StrictMode setup 复位 true）：自动额度查询等
  // 长循环以它判断中止——effect cleanup 会随 [accounts, loading] 依赖变化触发，
  // 用它做守卫会让同页 reload（20s 凭证回写/done 事件）误中止在途循环（审查修复）
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  /** 到期提醒：
   *  ① 池级保活：距 last_keepalive_at 超过 25 天（sid_guard 30 天滑动窗口临近耗尽）；
   *  ② 账号级：session_state=expired 或 session_expire_at 7 天内到期（有明文凭证的账号：manual/proxy 来源均可）。 */
  const checkExpiry = (list: DoubaoAccountView[]) => {
    const expired = list.filter((a) => a.session_state === 'expired');
    if (expired.length > 0) {
      pushToast('error', `${expired.length} 个豆包账号会话已判定过期：${expired.map((a) => a.name).join('、')}，请重新登录`);
    }
    const soon = list.filter((a) => {
      if (!a.session_expire_at || a.session_state === 'expired') return false;
      const t = new Date(a.session_expire_at.replace(' ', 'T')).getTime();
      return !Number.isNaN(t) && t - Date.now() < 7 * 24 * 3600 * 1000;
    });
    if (soon.length > 0) {
      pushToast('warn', `${soon.length} 个豆包账号会话 7 天内到期：${soon.map((a) => a.name).join('、')}`);
    }
    // 保活是池级全局任务：取最新一次（对齐 Overview 口径，合并审查 D-L2——
    // find 首个非空值可能命中滞留旧时间戳的老账号，误报「超 25 天未保活」）
    const lastKa = list
      .map((a) => a.last_keepalive_at)
      .filter((t): t is string => !!t)
      .sort()
      .pop();
    if (!lastKa && list.length > 0) {
      // 无记录不提醒（老数据/未注册任务）
      return;
    }
    if (lastKa) {
      const t = new Date(lastKa.replace(' ', 'T')).getTime();
      if (!Number.isNaN(t) && Date.now() - t > 25 * 24 * 3600 * 1000) {
        pushToast('warn', `豆包已超过 25 天未保活（上次 ${lastKa}），会话可能临近失效，请运行保活或登录豆包刷新`);
      }
    }
  };

  const reload = async (notifyExpiry = false) => {
    // 请求序号守卫（仿 openEditDialog 的 credReqRef 模式）：旧响应到达时直接丢弃，不覆盖新一轮列表
    const seq = ++reloadSeqRef.current;
    setLoading(true);
    try {
      // 共享分组 + 标签（增强面：失败不阻塞账号列表，保留旧值）
      void Promise.all([api.groups.sharedList(), api.tags.list(), api.tags.map()])
        .then(([gs, tds, tm]) => {
          if (seq !== reloadSeqRef.current) return;
          setGroups(gs);
          setTagDefs(tds);
          setTagMap(tm);
        })
        .catch(() => undefined);
      const list = await api.doubao.accountsList();
      if (seq !== reloadSeqRef.current) return;
      setAccounts(list);
      setLoadFailed(false);
      if (notifyExpiry) checkExpiry(list);
      // C3：加载快照版本元数据（有快照的账号并行读取本地 JSON，供快照列悬停展示）
      const withSnapshot = list.filter((a) => a.has_snapshot);
      if (withSnapshot.length > 0) {
        const entries = await Promise.all(
          withSnapshot.map(async (a) => {
            try {
              return [a.user_id, await api.doubao.snapshotMeta(a.user_id)] as const;
            } catch {
              return [a.user_id, null] as const;
            }
          }),
        );
        if (seq !== reloadSeqRef.current) return;
        setSnapshotMetas(Object.fromEntries(entries));
      } else {
        setSnapshotMetas({});
      }
      // D1：对话数据备份状态（是否有备份 / 文件数，供快照列与按钮悬停提示）
      const chatEntries = await Promise.all(
        list.map(async (a) => {
          try {
            return [a.user_id, await api.doubao.chatdataInfo(a.user_id)] as const;
          } catch {
            return [a.user_id, null] as const;
          }
        }),
      );
      if (seq !== reloadSeqRef.current) return;
      setChatdataInfos(Object.fromEntries(chatEntries));
    } catch (err) {
      if (seq !== reloadSeqRef.current) return;
      setLoadFailed(true);
      pushToast('error', `读取豆包账号失败：${String(err)}`);
    } finally {
      // 过期请求不回落 loading：loading 归属最新一次 reload
      if (seq === reloadSeqRef.current) setLoading(false);
    }
  };

  useEffect(() => {
    void reload(true);
    // 切换/保存/快照操作完成（store 负责 toast），这里负责刷新列表。
    // 审查修复（P1-17）：卸载早于 listen promise resolve 时，push 进已丢弃的数组会导致
    // 监听器泄漏 + 已卸载组件 setState——disposed 标记保证晚到的 unlisten 立即执行。
    const cleanups: Array<() => void> = [];
    let disposed = false;
    const track = (p: Promise<() => void>) =>
      void p.then((u) => (disposed ? u() : cleanups.push(u)));
    track(listen('switch-done', () => void reload()));
    track(listen('save-login-done', () => void reload()));
    // 保活进度
    track(
      listen('keepalive-progress', (e) =>
        setKeepaliveProgress((prev) => [...prev.slice(-49), e.payload as string]),
      ),
    );
    track(
      listen('keepalive-done', (e) => {
        const ok = (e.payload as { success: boolean }).success;
        setKeepaliveRunning(false);
        pushToast(
          ok ? 'success' : 'error',
          ok ? '保活完成：豆包会话已滑动续期' : '保活未完成，请查看日志',
        );
        void reload();
      }),
    );
    return () => {
      disposed = true;
      cleanups.forEach((u) => u());
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** 代理抓包凭证自动回写：豆包客户端/网页版流量经过代理时，内置代理会抓到
   *  当前登录账号的 sessionid / sid_guard 并落盘；这里挂载时执行一次 + 每 20s 轮询，
   *  后端幂等（凭证内容未变化直接跳过），有写入才提示并刷新列表。 */
  useEffect(() => {
    let stopped = false;
    const apply = async () => {
      if (stopped) return;
      try {
        const applied = await api.doubao.credentialAutoApply();
        if (applied) {
          pushToast('success', `已自动写入代理抓到的会话凭证：${applied}`);
          void reload();
        }
      } catch {
        /* 静默：抓包文件不存在 / 无当前账号等属正常情况 */
      }
    };
    void apply();
    const timer = setInterval(() => void apply(), 20000);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** 会员额度自动查询：有会话凭证且从未查过额度的账号，进入本页后串行查询一次，
   *  结果缓存进账号池（后端回写），账号名后即显示会员/免费标识。
   *  查到额度窗口已用完时弹一次提醒（含重置时间）。 */
  const quotaAutoFetched = useRef(false);
  // 组件级挂载守卫 mountedRef 见组件头部声明（仅卸载置 false，StrictMode 双跑安全）
  const runQuotaAutoFetch = () => {
    if (quotaAutoFetched.current || loading || accounts.length === 0) return;
    const pending = accounts.filter((a) => a.session_state !== 'none' && !a.quota_checked_at);
    quotaAutoFetched.current = true;
    if (pending.length === 0) return;
    // 卸载守卫（审查修复）：循环判组件级 mountedRef，仅在真正卸载时中止——
    // effect cleanup 随 [accounts, loading] 依赖变化触发，同页 20s 凭证回写/
    // done 事件的 reload 会误中止在途循环，而 quotaAutoFetched 已置位、本次
    // 会话不再补查；卸载后不再请求、不再 toast、不再触发 reload
    (async () => {
      for (const a of pending) {
        if (!mountedRef.current) return;
        try {
          const r = await api.doubao.fetchQuota(a.user_id);
          if (!mountedRef.current) return;
          const exhaustedWin = (r.parsed?.items ?? []).find(
            (it) => 'used_percent' in it && (it.exhausted || it.used_percent >= 100),
          );
          if (exhaustedWin && 'reset_at' in exhaustedWin) {
            pushToast(
              'warn',
              `账号 ${a.name} 的「${exhaustedWin.name}」额度已用完${exhaustedWin.reset_at ? `，${exhaustedWin.reset_at} 重置` : ''}`,
            );
          }
        } catch (err) {
          if (!mountedRef.current) return;
          // 查询失败不再静默：提示原因（常见：凭证过期 710012001 / 接口未配置），下次进入页面会重试
          pushToast('warn', `账号 ${a.name} 额度自动查询失败：${String(err)}`);
        }
      }
      if (!mountedRef.current) return;
      void reload();
    })();
  };

  useEffect(() => {
    runQuotaAutoFetch();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [accounts, loading]);

  /** 立即保活：启动豆包 8s 联网滑动续期后优雅关闭（运行中则跳过） */
  const doKeepalive = async () => {
    setKeepaliveRunning(true);
    setKeepaliveProgress([]);
    try {
      await api.doubao.keepaliveRun();
      pushToast('info', '保活已启动，请稍候（约 12 秒）…');
    } catch (err) {
      setKeepaliveRunning(false);
      pushToast('error', `保活失败：${String(err)}`);
    }
  };

  /** 打开「保存当前登录态」弹框：自动探测当前登录 uid（Doubao 数据目录 public_config.json，平台路径见弹框文案）预填 */
  const openSaveLoginDialog = async () => {
    setUidInput('');
    setNameInput('');
    setDialog({ mode: 'save-login' });
    try {
      const uid = await api.doubao.detectUid();
      if (uid) {
        setUidInput(uid);
      } else {
        pushToast('info', '未能自动识别当前豆包账号，请手动输入 user_id');
      }
    } catch {
      /* 探测失败静默，保持手动输入 */
    }
  };

  const submitSaveLogin = async () => {
    const uid = uidInput.trim();
    if (!uid) {
      pushToast('warn', '请输入账号 user_id');
      return;
    }
    setDialog(null);
    // 沿用现有管线：关豆包 → 快照到 profiles_doubao/<uid> → 重启（NDJSON 进度）
    await saveCurrentLogin(uid, 'Doubao');
    // 无论是否填别名都入池（快照已生成，池里有元数据后可直接编辑别名/凭证）
    api.doubao.accountSave(uid, nameInput.trim() || undefined).catch((err) => {
      pushToast('error', `账号 ${uid} 入池失败：${String(err)}`);
    });
  };

  /** 行内改分组：doubao_account_save 仅传 groupId（name/note 不传 = 保持不变） */
  const moveGroup = async (uid: string, gid: string | null) => {
    try {
      await api.doubao.accountSave(uid, undefined, undefined, gid);
      setAccounts((prev) => prev.map((a) => (a.user_id === uid ? { ...a, group_id: gid } : a)));
      pushToast('success', '分组已更新');
    } catch (err) {
      pushToast('error', `更新分组失败：${String(err)}`);
    }
  };

  /** 打开编辑弹框：凭证字段按需从后端取完整值回填（列表接口只回掩码值，不可直接当原文编辑） */
  const openEditDialog = (a: DoubaoAccountView) => {
    setEditName(a.name === a.user_id ? '' : a.name);
    setEditNote(a.note);
    setEditGroupId(a.group_id);
    setEditSessionId('');
    setEditSidGuard('');
    setEditTtwid('');
    setDialog({ mode: 'edit', userId: a.user_id, name: a.name, note: a.note });
    // 打开时重置读取失败标记（重新打开弹框会重新拉取凭证，恢复可保存）
    setCredLoadFailed(false);
    const seq = ++credReqRef.current;
    setCredLoading(true);
    api.doubao
      .getCredential(a.user_id)
      .then((c) => {
        if (credReqRef.current !== seq) return;
        setEditSessionId(c.session_id ?? '');
        setEditSidGuard(c.sid_guard ?? '');
        setEditTtwid(c.ttwid ?? '');
        setCredLoadFailed(false);
      })
      .catch((err) => {
        if (credReqRef.current !== seq) return;
        setCredLoadFailed(true);
        pushToast('error', `读取会话凭证失败：${String(err)}`);
      })
      .finally(() => {
        if (credReqRef.current === seq) setCredLoading(false);
      });
  };

  /** 从代理抓包文件读取最新抓到的豆包会话凭证，预填编辑弹框（免手动抄写） */
  const doFillCaptured = async () => {
    if (!dialog || dialog.mode !== 'edit') return;
    try {
      const c = await api.doubao.capturedCredential();
      if (!c) {
        pushToast(
          'warn',
          '暂未抓到凭证：请先在顶栏「启动代理」，再用浏览器（走系统代理）登录网页版 doubao.com，然后回到这里点此填充',
        );
        return;
      }
      setEditSessionId(c.session_id);
      if (c.sid_guard) setEditSidGuard(c.sid_guard);
      if (c.ttwid) setEditTtwid(c.ttwid);
      pushToast(
        'success',
        `已填入抓包凭证（抓到于 ${c.captured_at}）${c.ttwid ? '，含 ttwid' : '（未抓到 ttwid，对话导出需手动补充）'}。请确认网页版登录的就是账号 ${dialog.userId}`,
      );
    } catch (err) {
      pushToast('error', `读取抓包凭证失败：${String(err)}`);
    }
  };

  const submitEdit = async () => {
    if (!dialog || dialog.mode !== 'edit') return;
    // 凭证回填进行中禁止提交：输入框尚未回填完整值，此时提交会把空串当"清空"上送
    if (credLoading) return;
    try {
      // 分组：editGroupId 为 null（未分组）时传 '' 清空，非空串传 id；均与弹框选择一致
      await api.doubao.accountSave(
        dialog.userId,
        editName.trim() || dialog.userId,
        editNote.trim(),
        editGroupId ?? '',
      );
      // 凭证读取失败时跳过凭证保存（防误清空），别名/备注/分组仍按上方 accountSave 路径照常保存
      if (!credLoadFailed) {
        // 凭证字段已回填现有值：修改即覆盖，清空后保存即删除凭证（ttwid 仅非空时更新，清空不影响）。
        // sid_guard 传空串（非 undefined）：后端 None=保留、Some("")=清除——undefined 会被
        // tauri 层转 null 折成 None，「清空 sid_guard 保存即删除凭证」的弹框承诺落空
        await api.doubao.accountSetCredential(
          dialog.userId,
          editSessionId.trim() || undefined,
          editSidGuard.trim(),
          editTtwid.trim() || undefined,
        );
      }
      pushToast('success', '账号信息已更新');
      setDialog(null);
      void reload();
    } catch (err) {
      pushToast('error', `更新失败：${String(err)}`);
    }
  };

  /** 删除账号：移出账号池 + 删除该账号快照文件（弹框确认，不可恢复） */
  const doRemove = (uid: string) => {
    setRemoveTarget(uid);
  };

  const confirmRemove = async () => {
    const uid = removeTarget;
    if (!uid || removing) return;
    setRemoving(true);
    try {
      const hasSnapshot = accounts.find((a) => a.user_id === uid)?.has_snapshot;
      // 两步分别 try/catch（2026-12 审查 P3）：账号池删除成功而快照删除失败时，
      // 账号实际已移出池——部分成功此前被整体报「删除失败」，误导用户重删
      await withMinDelay((async () => {
        await api.doubao.accountRemove(uid);
        if (hasSnapshot) {
          try {
            await api.profiles.delete(uid, 'Doubao');
            pushToast('info', `账号 ${uid} 已删除（含快照）`);
          } catch (snapErr) {
            pushToast('warn', `账号 ${uid} 已移出账号池，但快照文件删除失败：${String(snapErr)}`);
          }
        } else {
          pushToast('info', `账号 ${uid} 已删除`);
        }
      })());
      await reload();
    } catch (err) {
      pushToast('error', `删除失败：${String(err)}`);
    } finally {
      setRemoving(false);
      setRemoveTarget(null);
    }
  };

  /** 运行续期巡检：有明文凭证（manual/proxy 来源均可）的账号在线探活；若全部账号都未录入凭证，
   *  自动回退为 KeepAlive 保活（让豆包客户端自己滑动续期），避免"点了没效果"。 */
  const doRenew = async () => {
    setRenewRunning(true);
    setRenewSummary(null);
    try {
      const s = await api.doubao.renewRun(false);
      setRenewSummary(s);
      if (s.renew) {
        const { ok, expired, error, skipped } = s.renew;
        // 全部因无凭证跳过 → 探活路径不可用，自动改走保活
        if (ok === 0 && expired === 0 && error === 0 && skipped > 0) {
          pushToast(
            'info',
            `${skipped} 个账号未录入会话凭证（sessionid），无法在线探活——已自动改用保活方式续期会话`,
          );
          setRenewRunning(false);
          void doKeepalive();
          return;
        }
        pushToast(expired > 0 ? 'warn' : 'success', `巡检完成：有效 ${ok}，过期 ${expired}，异常 ${error}`);
      }
      await reload();
    } catch (err) {
      pushToast('error', `巡检失败：${String(err)}`);
    } finally {
      setRenewRunning(false);
    }
  };

  // 看门狗 effect：切换/保存 90s（对齐 Trae/Buddy 页）+ 保活 60s 本地兜底
  //（保活正常约 12 秒；keepalive-done 终态已由后端 catch_unwind 保证，此处仅防御）
  useEffect(() => {
    if (!switchingTo && !savingLogin) {
      setLockTimedOut(false);
      return;
    }
    setLockTimedOut(false);
    const timer = setTimeout(() => {
      setLockTimedOut(true);
      clearSwitchLocks();
      pushToast('warn', '切换/保存超过 90 秒未收到完成事件，已解除按钮锁定；结果请以日志与列表状态为准');
    }, 90_000);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [switchingTo, savingLogin]);

  useEffect(() => {
    if (!keepaliveRunning) return;
    const timer = setTimeout(() => {
      setKeepaliveRunning(false);
      pushToast('warn', '保活超过 60 秒未收到完成事件，已解除按钮锁定；结果请以日志与列表状态为准');
    }, 60_000);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [keepaliveRunning]);

  const anyBusy =
    renewRunning ||
    keepaliveRunning ||
    // 任一账号在途即全局忙碌（行级键控化后的全局口径；后端 checkin_single 无轮次锁，
    // 跨账号并发禁入——对齐 mac 侧 3.9.0 审查 M-6 语义）
    Object.values(quotaRunningFor).some(Boolean) ||
    Object.values(checkinRunningFor).some(Boolean) ||
    !!chatBusyFor ||
    ((!!switchingTo || !!savingLogin) && !lockTimedOut);

  /** 查询会员额度（需该账号已有会话凭证；成功后结果会缓存进账号池，徽标/悬停提示随之更新） */
  const doFetchQuota = async (a: DoubaoAccountView) => {
    if (a.session_state === 'none') {
      pushToast(
        'warn',
        `账号 ${a.name} 尚无会话凭证：开启代理后豆包流量经过代理即可自动写入凭证，或在该账号的编辑弹框中手动录入`,
      );
      return;
    }
    // 函数式更新按 uid 置位：连续操作不同账号时忙碌态互不覆盖
    setQuotaRunningFor((m) => ({ ...m, [a.user_id]: true }));
    setQuotaResult(null);
    try {
      const r = await api.doubao.fetchQuota(a.user_id);
      setQuotaResult({ userId: a.user_id, result: r });
      await reload();
    } catch (err) {
      pushToast('error', `额度查询失败：${String(err)}`);
    } finally {
      // 仅清除本账号标记（函数式更新，不抹掉其它账号的忙碌态）
      setQuotaRunningFor((m) => {
        const next = { ...m };
        delete next[a.user_id];
        return next;
      });
    }
  };

  /** 单账号每日签到（landing/checkin 端点；已签当天幂等跳过，成功后回写总额度缓存并刷新看板） */
  const doCheckin = async (a: DoubaoAccountView) => {
    if (a.session_state === 'none') {
      pushToast('warn', `账号 ${a.name} 尚无会话凭证，无法签到：开启代理自动写入或编辑弹框手动录入`);
      return;
    }
    // 函数式更新按 uid 置位：连续操作不同账号时忙碌态互不覆盖
    setCheckinRunningFor((m) => ({ ...m, [a.user_id]: true }));
    try {
      // 返回契约：single → { ok, outcome: { status, message, ... } | null, skipped?, finished_at }
      const r = (await api.doubao.checkinRun(a.user_id)) as {
        outcome?: { status?: string; message?: string } | null;
        skipped?: string;
      };
      if (r.skipped) {
        // 跨进程轮次锁未取得（调度/另一进程正在签到）：如实提示而非假成功
        pushToast('info', `账号 ${a.name} 签到跳过：${r.skipped}`);
        return;
      }
      const o = r.outcome;
      if (o?.status === 'fail') {
        pushToast('error', `账号 ${a.name} 签到失败：${o.message ?? '未知错误'}`);
      } else {
        pushToast('success', `账号 ${a.name} 签到完成：${o?.message ?? 'OK'}`);
      }
    } catch (err) {
      pushToast('error', `签到失败：${String(err)}`);
    } finally {
      // 仅清除本账号标记（函数式更新，不抹掉其它账号的忙碌态）
      setCheckinRunningFor((m) => {
        const next = { ...m };
        delete next[a.user_id];
        return next;
      });
      await reload();
    }
  };

  /** D1：备份对话数据（IndexedDB / DoubaoStorage 客户端状态；自动先关豆包，覆盖式备份） */
  const doChatBackup = (a: DoubaoAccountView) => {
    setChatConfirm({ kind: 'backup', account: a });
  };

  /** D1：恢复对话数据备份到豆包（自动先关豆包；恢复后打开豆包会从云端同步最新对话） */
  const doChatRestore = (a: DoubaoAccountView) => {
    setChatConfirm({ kind: 'restore', account: a });
  };

  /** D2：导出对话记录（官方 API 拉取会话列表+消息 → markdown/json 到 data/exports/） */
  const doExportChats = (a: DoubaoAccountView) => {
    if (a.session_state === 'none') {
      pushToast(
        'warn',
        `账号 ${a.name} 尚无会话凭证（sessionid/ttwid）：开启代理后豆包流量经过代理即可自动写入，或在该账号的编辑弹框中手动录入`,
      );
      return;
    }
    setChatConfirm({ kind: 'export', account: a });
  };

  /** 确认弹框统一执行入口：原 confirm 后逻辑保持不变（补 withMinDelay 保证忙碌态可见） */
  const runChatConfirm = async () => {
    if (!chatConfirm || chatConfirmBusy) return;
    const { kind, account: a } = chatConfirm;
    setChatConfirmBusy(true);
    setChatBusyFor(a.user_id);
    try {
      if (kind === 'backup') {
        const r = await withMinDelay(api.doubao.chatdataBackup(a.user_id));
        pushToast('success', `对话数据备份完成：${r.files} 个文件（data/doubao_chats/）`);
        await reload();
      } else if (kind === 'restore') {
        const r = await withMinDelay(api.doubao.chatdataRestore(a.user_id));
        pushToast('success', `对话数据恢复完成：${r.files} 个文件，重新打开豆包即可生效`);
      } else {
        pushToast('info', `正在导出 ${a.name} 的对话记录，请稍候…`);
        const r = await withMinDelay(api.doubao.exportChats(a.user_id));
        pushToast('success', `导出完成：${r.conversations} 个会话 / ${r.messages} 条消息 → ${r.md_path}`);
        await reload();
      }
    } catch (err) {
      const label = kind === 'backup' ? '对话数据备份失败' : kind === 'restore' ? '对话数据恢复失败' : '对话导出失败';
      pushToast('error', `${label}：${String(err)}`);
    } finally {
      setChatBusyFor(null);
      setChatConfirmBusy(false);
      setChatConfirm(null);
    }
  };

  /** 会员/免费标识（quota_checked_at 非空 = 已查询过） */
  const quotaBadge = (a: DoubaoAccountView) => {
    if (!a.quota_checked_at) return null;
    if (a.quota_level) return <Badge tone="amber">{a.quota_level}</Badge>;
    return <Badge tone="slate">免费</Badge>;
  };

  /** 悬停账号名时的额度提示（额度状态 / 会员 / 到期时间） */
  const quotaTip = (a: DoubaoAccountView) => {
    if (!a.quota_checked_at) {
      return a.session_state === 'none'
        ? '额度未查询：该账号尚无会话凭证（开启代理自动写入，或编辑弹框手动录入）'
        : '额度未查询：有会话凭证的账号会自动查询，也可点击「额度」图标手动查询';
    }
    return [
      `会员：${a.quota_level || '免费'}`,
      `到期时间：${a.quota_expire_at || '—（免费 / 长期有效）'}`,
      `额度状态：${a.quota_summary || '未识别到额度条目'}`,
      `查询时间：${a.quota_checked_at}`,
    ].join('\n');
  };

  /** 解析 sid_guard（格式 sid|创建秒|有效期秒|…）→ 到期时间；无法解析返回 null。
   *  池内存储为 Set-Cookie 下发的 URL 编码原样（| 为 %7C），解析前先解码。 */
  const sidGuardExpiry = (sidGuard: string | null): Date | null => {
    if (!sidGuard) return null;
    let v = sidGuard;
    if (v.includes('%')) {
      try {
        v = decodeURIComponent(v);
      } catch {
        /* 保留原值 */
      }
    }
    const parts = v.split('|');
    if (parts.length < 3) return null;
    // sid_guard 结构：<sid>|<创建时间戳·秒>|<有效期·秒>|…（与 doubao_renew.parse_sid_guard 对齐）
    const createSec = Number(parts[1]);
    const ttlSec = Number(parts[2]);
    if (!Number.isFinite(createSec) || !Number.isFinite(ttlSec) || createSec <= 0 || ttlSec <= 0) return null;
    return new Date(createSec * 1000 + ttlSec * 1000);
  };

  /** 会话状态徽标（B3 到期分层：有效 → ≤7 天内到期黄色提醒 → 已过期红色） */
  const sessionBadge = (a: DoubaoAccountView) => {
    if (a.session_state === 'expired') return <Badge tone="red">已过期</Badge>;
    if (a.session_state === 'ok' || a.session_state === 'unknown') {
      const expiry = sidGuardExpiry(a.sid_guard);
      if (expiry) {
        const daysLeft = Math.floor((expiry.getTime() - Date.now()) / 86400000);
        if (daysLeft < 0) return <Badge tone="red">凭证已到期</Badge>;
        if (daysLeft <= 7) {
          return (
            <Badge tone="amber" title={`会话凭证 ${daysLeft === 0 ? '今天' : `${daysLeft} 天后`}（${expiry.toLocaleDateString()}）到期，请及时保活或重新登录`}>
              {daysLeft === 0 ? '今天到期' : `${daysLeft} 天后到期`}
            </Badge>
          );
        }
      }
      if (a.session_state === 'ok') {
        return <Badge tone="green">有效{expiry ? ` · ${expiry.toLocaleDateString()} 到期` : ''}</Badge>;
      }
      return <Badge tone="amber">未探活</Badge>;
    }
    return <span className="text-xs text-slate-400">—</span>;
  };

  /** C3：快照列悬停提示（版本元数据：schema / Chromium 版本 / 生成时间 / IndexedDB） */
  const snapshotTip = (a: DoubaoAccountView): string => {
    if (!a.has_snapshot) return '无快照';
    const m = snapshotMetas[a.user_id];
    if (!m) return '旧版快照（无版本元数据）：恢复时跳过版本校验，建议重新保存一次登录态';
    if (m.schema_version === 0) return `旧版快照 · Chromium ${m.chromium_version}：无元数据，恢复时跳过 schemaVersion 校验`;
    return [
      `快照版本：schema v${m.schema_version}`,
      m.chromium_version ? `生成时豆包内核：Chromium ${m.chromium_version}` : '',
      m.created_at ? `生成时间：${m.created_at}` : '',
      m.include_idb ? '已纳入 IndexedDB（对话历史随账号迁移）' : '未纳入 IndexedDB（可在环境配置开启）',
    ]
      .filter(Boolean)
      .join('\n');
  };

  /** 分组筛选（chips 单选，对齐 Trae 账号列表）：all / ungrouped / 分组 id */
  const filtered = useMemo(() => {
    if (chipFilter === 'all') return accounts;
    if (chipFilter === 'ungrouped') return accounts.filter((a) => !a.group_id);
    return accounts.filter((a) => a.group_id === chipFilter);
  }, [accounts, chipFilter]);

  return (
    <div className="animate-fade-in">
      <PageHeader
        title="豆包 · 账号管理"
        desc="多账号快照保存与一键切换 · 快照存 data/profiles_doubao/<uid>/"
        leftExtra={
          <button
            onClick={() => setHelpOpen(true)}
            title="使用帮助"
            className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-sky-100 text-sky-600 shadow-sm transition hover:bg-sky-200 hover:shadow dark:bg-sky-500/15 dark:text-sky-300 dark:hover:bg-sky-500/25"
          >
            <HelpCircle size={17} />
          </button>
        }
        actions={
          <>
            <button onClick={() => void reload()} className="btn-outline" disabled={loading}>
              <RefreshCw size={15} className={loading ? 'animate-spin' : ''} /> 刷新
            </button>
            <button onClick={() => void doRenew()} className="btn-outline" disabled={anyBusy}>
              <ShieldCheck size={15} /> {renewRunning ? '巡检中…' : '续期巡检'}
            </button>
            <button onClick={() => void doKeepalive()} className="btn-outline" disabled={anyBusy}>
              <Timer size={15} /> {keepaliveRunning ? '保活中…' : '立即保活'}
            </button>
            <button onClick={() => void openSaveLoginDialog()} className="btn-outline" disabled={anyBusy}>
              <Save size={15} /> 保存当前登录态
            </button>
            <button onClick={() => setGroupOpen(true)} className="btn-outline" disabled={anyBusy}>
              <FolderCog size={15} /> 分组管理
            </button>
            <button onClick={() => setTagsOpen(true)} className="btn-outline" disabled={anyBusy}>
              <Tags size={15} /> 标签管理
            </button>
          </>
        }
      />

      {/* 切换 / 保存进度（复用全局 NDJSON 事件管线，与 Trae/Buddy 页共用组件） */}
      <SwitchProgressPanel />

      {/* 保活进度（P3，NDJSON 事件） */}
      {keepaliveRunning && (
        <div className="mt-5 rounded-lg border border-emerald-300 bg-emerald-50 p-3 dark:border-emerald-700 dark:bg-emerald-900/20">
          <div className="mb-1 text-xs font-medium text-emerald-700 dark:text-emerald-300">
            正在保活（启动豆包 → 等待会话联网刷新 → 关闭）…
          </div>
          <div className="max-h-32 space-y-0.5 overflow-auto font-mono text-xs text-emerald-600 dark:text-emerald-400">
            {keepaliveProgress.length === 0 ? (
              <div>等待中...</div>
            ) : (
              keepaliveProgress.map((line, i) => <div key={i}>{line}</div>)
            )}
          </div>
        </div>
      )}

      {/* 续期巡检摘要 */}
      {renewSummary && (
        <div className="mt-5 card p-4 text-xs text-slate-500 dark:text-zinc-400">
          <div className="mb-1 flex items-center gap-2 text-sm font-medium text-slate-700 dark:text-zinc-200">
            <ShieldCheck size={15} className="text-emerald-500" /> 续期巡检结果
            <span className="text-xs font-normal text-slate-400">{renewSummary.finished_at}</span>
          </div>
          {renewSummary.renew && (
            <div className="mb-2">
              有效 {renewSummary.renew.ok} · 过期 {renewSummary.renew.expired} · 异常{' '}
              {renewSummary.renew.error} · 跳过 {renewSummary.renew.skipped}
              {renewSummary.renew.skipped > 0 ? '（未录入 sessionid 凭证，可在编辑弹框中录入后探活）' : ''}
              {renewSummary.sync ? ` · Cookie 同步 ${renewSummary.sync.synced} 个` : ''}
            </div>
          )}
          {renewSummary.accounts && renewSummary.accounts.length > 0 && (
            <div className="max-h-40 space-y-0.5 overflow-auto font-mono">
              {renewSummary.accounts.map((a) => (
                <div key={a.user_id}>
                  {a.user_id}: {RENEW_STATUS_LABEL[a.status] ?? a.status}
                  {a.detail ? `（${a.detail}）` : ''}
                  {a.renewed ? ' · 已续期' : ''}
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {/* 账号列表（分组筛选 chips，对齐 Trae 账号列表设计；分组/标签管理入口在页头） */}
      <div className="mt-5 card p-4">
        {/* 分组筛选 chips：全部 / 未分组 / 各分组（带色点 + 计数） */}
        {accounts.length > 0 && groups.length > 0 && (
          <div className="mb-3 flex flex-wrap items-center gap-2 text-sm">
            <button
              onClick={() => setChipFilter('all')}
              className={`chip border ${chipFilter === 'all' ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
            >
              全部 ({accounts.length})
            </button>
            <button
              onClick={() => setChipFilter('ungrouped')}
              className={`chip border ${chipFilter === 'ungrouped' ? 'border-brand-500 text-brand-600' : 'border-slate-300 text-slate-500'}`}
            >
              未分组 ({accounts.filter((a) => !a.group_id).length})
            </button>
            {groups.map((g) => (
              <button
                key={g.id}
                onClick={() => setChipFilter(g.id)}
                className={`chip border ${chipFilter === g.id ? 'text-brand-600 dark:text-brand-400' : 'border-slate-300 text-slate-500'}`}
                style={{ borderColor: chipFilter === g.id ? g.color : undefined }}
              >
                <span className="inline-block h-2 w-2 rounded-full" style={{ background: g.color }} />
                {g.name} ({accounts.filter((a) => a.group_id === g.id).length})
              </button>
            ))}
          </div>
        )}

        {loading && accounts.length === 0 ? (
          // 首屏加载中（2026-12 审查 P3）：不闪「暂无账号」误导性空态
          <div className="py-8 text-center text-xs text-slate-400">加载中…</div>
        ) : loadFailed && accounts.length === 0 ? (
          // 读失败 ≠ 暂无账号（2026-12 三轮审查 P3）
          <div className="py-8 text-center text-xs text-slate-400">账号列表读取失败，请点击右上角刷新重试。</div>
        ) : accounts.length === 0 ? (
          <div className="py-8 text-center text-xs text-slate-400">
            暂无账号。登录豆包后点击右上角「保存当前登录态」建立首个快照。
          </div>
        ) : filtered.length === 0 ? (
          <div className="py-8 text-center text-xs text-slate-400">当前筛选条件下暂无账号。</div>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-sm">
              <thead className="bg-slate-50 text-xs uppercase text-slate-500 dark:bg-zinc-900">
                <tr>
                  <th className="whitespace-nowrap px-3 py-2 text-left">账号</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">分组</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">标签</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">额度</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">会话</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">快照</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">备注</th>
                  <th className="whitespace-nowrap px-3 py-2 text-left">修改时间</th>
                  <th className="whitespace-nowrap px-3 py-2 text-right">操作</th>
                </tr>
              </thead>
              <tbody>
                {filtered.map((a) => (
                  <tr key={a.user_id} className="row-hover border-t border-slate-200 dark:border-zinc-800">
                    <td className="px-3 py-2">
                      <div className="flex items-center gap-2" title={quotaTip(a)}>
                        <span className="font-medium">{a.name}</span>
                        {a.is_current && <Badge tone="green">当前</Badge>}
                        {quotaBadge(a)}
                        {quotaRunningFor[a.user_id] && <Badge tone="violet">查询中…</Badge>}
                      </div>
                      <div className="font-mono text-xs text-slate-400">{a.user_id}</div>
                    </td>
                    <td className="px-3 py-2">
                      <span className={anyBusy ? 'pointer-events-none opacity-50' : ''}>
                        <GroupSelect value={a.group_id} groups={groups} onChange={(gid) => void moveGroup(a.user_id, gid)} />
                      </span>
                    </td>
                    <td className="px-3 py-2">
                      <TagChips tagIds={tagMap[a.user_id] ?? []} allTags={tagDefs} onEdit={() => setTagEditTarget(a)} />
                    </td>
                    <td className="whitespace-nowrap px-3 py-2 text-xs">
                      {a.quota_total != null ? (
                        <div title={`最近签到：${a.checkin_last_date ?? '—'}${a.checkin_last_run_at ? ` · 巡检 ${a.checkin_last_run_at}` : ''}`}>
                          <div className="font-medium text-amber-600 dark:text-amber-400">
                            {a.quota_total.toLocaleString()}
                          </div>
                          {a.checkin_continuous_days != null && a.checkin_continuous_days > 0 && (
                            <div className="text-slate-400">连续签 {a.checkin_continuous_days} 天</div>
                          )}
                        </div>
                      ) : (
                        <span className="text-slate-400" title="额度巡检/数据同步后自动回写（与签到无关）">
                          —
                        </span>
                      )}
                    </td>
                    <td className="whitespace-nowrap px-3 py-2">{sessionBadge(a)}</td>
                    <td className="px-3 py-2 text-xs">
                      {a.has_snapshot ? (
                        <div title={snapshotTip(a)}>
                          <div className="text-emerald-600 dark:text-emerald-400">已保存</div>
                          <div className="text-slate-400">
                            {fmtSize(a.size_bytes)} · {a.file_count} 文件
                          </div>
                        </div>
                      ) : (
                        <span className="text-slate-400">无快照</span>
                      )}
                      {chatdataInfos[a.user_id]?.backed && (
                        <div
                          className="mt-1 text-teal-600 dark:text-teal-400"
                          title={`对话数据已独立备份（${chatdataInfos[a.user_id]?.backed_at ?? '—'}，${chatdataInfos[a.user_id]?.files} 文件），可用「恢复对话数据」回写本机`}
                        >
                          对话已备份
                        </div>
                      )}
                      {/* 备份中断残留（2026-12 审查）：唯一数据滞留 <uid>.bak 自动恢复失败，
                          琥珀徽标提示可手工恢复（防用户以为无备份） */}
                      {!chatdataInfos[a.user_id]?.backed && chatdataInfos[a.user_id]?.orphaned_bak && (
                        <div
                          className="mt-1 text-amber-600 dark:text-amber-400"
                          title={`检测到上次备份中断的残留数据（${chatdataInfos[a.user_id]?.bak_path ?? `data/doubao_chats/${a.user_id}.bak`}），后端自动恢复失败时可手动将其改名为同名 <uid> 目录后重试「恢复对话数据」`}
                        >
                          备份中断残留
                        </div>
                      )}
                    </td>
                    <td className="max-w-40 truncate px-3 py-2 text-xs text-slate-500" title={a.note}>
                      {a.note || '—'}
                    </td>
                    <td className="whitespace-nowrap px-3 py-2 text-xs text-slate-500">
                      {a.last_modified || a.added_at || '—'}
                    </td>
                    <td className="px-3 py-2">
                      <div className="flex justify-end gap-1">
                        <button
                          title="一键以该账号打开豆包：恢复快照后直接启动（代理运行中自动注入代理）"
                          onClick={() => void openDoubaoAs(a.user_id, proxy.running ? proxy.port : undefined)}
                          disabled={anyBusy || !a.has_snapshot}
                          className="btn-ghost !p-2 text-violet-500 hover:bg-violet-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-violet-500/10"
                        >
                          <Rocket size={14} />
                        </button>
                        <button
                          title="切换到此账号（自动备份当前登录态到 last 槽 + 原账号槽）"
                          onClick={() => void switchTo(a.user_id, 'Doubao')}
                          disabled={anyBusy || !a.has_snapshot}
                          className="btn-ghost !p-2 text-emerald-600 hover:bg-emerald-50 disabled:cursor-not-allowed disabled:opacity-40 dark:text-emerald-400 dark:hover:bg-emerald-500/10"
                        >
                          <LogIn size={14} />
                        </button>
                        <button
                          title="查询/刷新会员额度（结果缓存后悬停账号名可查看额度状态 / 会员 / 到期时间）"
                          onClick={() => void doFetchQuota(a)}
                          disabled={anyBusy || !!quotaRunningFor[a.user_id]}
                          className="btn-ghost !p-2 text-amber-500 hover:bg-amber-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-amber-500/10"
                        >
                          {quotaRunningFor[a.user_id] ? (
                            <Loader2 size={14} className="animate-spin" />
                          ) : (
                            <Coins size={14} />
                          )}
                        </button>
                        <button
                          title="每日签到（landing/checkin；当天已签幂等跳过，成功后回写总额度）"
                          onClick={() => void doCheckin(a)}
                          disabled={anyBusy || !!checkinRunningFor[a.user_id]}
                          className="btn-ghost !p-2 text-rose-400 hover:bg-rose-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-rose-500/10"
                        >
                          {checkinRunningFor[a.user_id] ? (
                            <Loader2 size={14} className="animate-spin" />
                          ) : (
                            <CalendarCheck size={14} />
                          )}
                        </button>
                        <button
                          title={
                            chatdataInfos[a.user_id]?.backed
                              ? `备份对话数据到 data/doubao_chats/（上次：${chatdataInfos[a.user_id]?.backed_at ?? '—'}，${chatdataInfos[a.user_id]?.files} 文件）`
                              : '备份对话数据（IndexedDB / DoubaoStorage 客户端状态，自动先关豆包）'
                          }
                          onClick={() => void doChatBackup(a)}
                          disabled={anyBusy || chatBusyFor === a.user_id}
                          className="btn-ghost !p-2 text-teal-500 hover:bg-teal-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-teal-500/10"
                        >
                          {chatBusyFor === a.user_id ? (
                            <Loader2 size={14} className="animate-spin" />
                          ) : (
                            <DatabaseBackup size={14} />
                          )}
                        </button>
                        <button
                          title={
                            chatdataInfos[a.user_id]?.backed
                              ? `恢复对话数据备份到本机豆包（备份时间 ${chatdataInfos[a.user_id]?.backed_at ?? '—'}）`
                              : chatdataInfos[a.user_id]?.orphaned_bak
                                ? '检测到备份中断残留（唯一数据滞留 <uid>.bak），后端会先尝试自动恢复后继续恢复流程'
                                : '恢复对话数据（尚无备份，请先点击左侧备份图标）'
                          }
                          onClick={() => void doChatRestore(a)}
                          disabled={
                            anyBusy ||
                            chatBusyFor === a.user_id ||
                            (!chatdataInfos[a.user_id]?.backed && !chatdataInfos[a.user_id]?.orphaned_bak)
                          }
                          className="btn-ghost !p-2 text-sky-600 hover:bg-sky-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-sky-500/10"
                        >
                          <ArchiveRestore size={14} />
                        </button>
                        <button
                          title="导出对话记录（官方接口拉取会话与消息 → data/exports/ 生成 markdown + json；需已录入凭证）"
                          onClick={() => void doExportChats(a)}
                          disabled={anyBusy || chatBusyFor === a.user_id}
                          className="btn-ghost !p-2 text-indigo-500 hover:bg-indigo-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-indigo-500/10"
                        >
                          <Download size={14} />
                        </button>
                        <button
                          title="编辑别名 / 备注 / 会话凭证"
                          onClick={() => openEditDialog(a)}
                          disabled={anyBusy}
                          className="btn-ghost !p-2"
                        >
                          <Pencil size={14} />
                        </button>
                        <button
                          title="删除账号（含快照，不可恢复）"
                          onClick={() => doRemove(a.user_id)}
                          disabled={anyBusy}
                          className="btn-ghost !p-2 text-rose-500 hover:bg-rose-50 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-rose-500/10"
                        >
                          <Trash2 size={14} />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        <div className="mt-3 text-xs text-slate-400">
          「以账号打开」= 恢复该账号快照后直接启动豆包（代理运行中自动注入代理）；「切换」= 关闭豆包 →
          当前登录态自动备份（last 槽 + 原账号槽）→ 恢复目标快照 → 重启豆包。
          会话保活与每日定时任务在「环境配置」页设置；有会话凭证的账号会自动查询会员额度并在账号名后显示会员/免费标识，悬停账号名可查看详情。
          「日历」图标 = 单账号每日签到（当日已签幂等跳过）；签到成功后回写总额度与连续签到天数，定时签到在「环境配置 → 每日签到」开启。
          账号行新增的「备份对话数据 / 恢复对话数据 / 导出对话」图标用于对话历史保护与迁移，详见右上角帮助。
        </div>
      </div>

      {/* 会员额度结果弹框 */}
      <Modal
        open={!!quotaResult}
        onClose={() => setQuotaResult(null)}
        title={`会员额度 · ${accounts.find((a) => a.user_id === quotaResult?.userId)?.name ?? quotaResult?.userId ?? ''}`}
        size="lg"
      >
        {quotaResult && (
          <div className="space-y-3">
            <div className="flex flex-wrap items-center gap-2 text-sm">
              {quotaResult.result.parsed.level != null ? (
                <Badge tone="violet">会员等级：{quotaResult.result.parsed.level}</Badge>
              ) : (
                <Badge tone="slate">未识别到会员等级字段</Badge>
              )}
              {quotaResult.result.parsed.expire_at && (
                <Badge tone="green">到期：{quotaResult.result.parsed.expire_at}</Badge>
              )}
              {quotaResult.result.parsed.is_gift && <Badge tone="amber">活动赠送</Badge>}
              <Badge tone="slate">HTTP {quotaResult.result.http_status}</Badge>
            </div>
            {quotaResult.result.parsed.items.length > 0 ? (
              <div className="space-y-2">
                {quotaResult.result.parsed.items.map((it, i) => {
                  if ('used_percent' in it) {
                    // quota/summary 窗口结构：当前时段 / 近 7 天，used_percent + reset_at
                    const pct = Math.max(0, Math.min(100, Number(it.used_percent) || 0));
                    return (
                      <div key={i} className="rounded-lg border border-slate-100 p-3 dark:border-zinc-800">
                        <div className="flex items-center justify-between text-sm">
                          <span className="font-medium">{it.name}</span>
                          <span className={`text-xs ${it.exhausted ? 'text-rose-500' : 'text-slate-500'}`}>
                            {it.exhausted ? '已用完' : `已用 ${it.used_percent}%`}
                            {it.reset_at ? ` · ${it.reset_at} 重置` : ''}
                          </span>
                        </div>
                        <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-slate-100 dark:bg-zinc-800">
                          <div
                            className={`h-full rounded-full ${it.exhausted ? 'bg-rose-400' : 'bg-gradient-to-r from-emerald-500 to-teal-400'}`}
                            style={{ width: `${pct}%` }}
                          />
                        </div>
                      </div>
                    );
                  }
                  const total = Number(it.total);
                  const left = it.left != null ? Number(it.left) : null;
                  const pct = Number.isFinite(total) && total > 0 && left != null && Number.isFinite(left) ? Math.max(0, Math.min(100, (left / total) * 100)) : null;
                  return (
                    <div key={i} className="rounded-lg border border-slate-100 p-3 dark:border-zinc-800">
                      <div className="flex items-center justify-between text-sm">
                        <span className="font-medium">{it.name}</span>
                        <span className="text-xs text-slate-500">
                          {left != null ? `剩余 ${it.left} / ${it.total}` : `总量 ${it.total}`}
                          {it.used != null ? ` · 已用 ${it.used}` : ''}
                        </span>
                      </div>
                      {pct != null && (
                        <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-slate-100 dark:bg-zinc-800">
                          <div
                            className="h-full rounded-full bg-gradient-to-r from-emerald-500 to-teal-400"
                            style={{ width: `${pct}%` }}
                          />
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            ) : (
              <div className="rounded-lg bg-slate-50 p-3 text-xs text-slate-500 dark:bg-zinc-900 dark:text-zinc-400">
                未从响应中识别出额度条目。若接口返回结构与预期不同，请根据下方键路径调整接口地址后重试。
              </div>
            )}
            {quotaResult.result.parsed.subscription?.active ? (
              <div className="rounded-lg border border-slate-100 p-3 dark:border-zinc-800">
                <div className="mb-1.5 text-xs font-medium text-slate-500 dark:text-zinc-400">订阅记录</div>
                <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-sm">
                  <span className="font-medium">{quotaResult.result.parsed.subscription.name}</span>
                  {quotaResult.result.parsed.subscription.period_days != null && (
                    <span className="text-slate-500">{quotaResult.result.parsed.subscription.period_days} 天</span>
                  )}
                  {quotaResult.result.parsed.subscription.is_gift && <Badge tone="amber">活动赠送</Badge>}
                  <Badge tone="green">生效中</Badge>
                </div>
                <div className="mt-1 text-xs text-slate-400">
                  {quotaResult.result.parsed.subscription.start_at ?? '—'} 起 ·{' '}
                  {quotaResult.result.parsed.subscription.expire_at ?? '—'} 到期
                </div>
              </div>
            ) : (
              <div className="rounded-lg bg-slate-50 p-3 text-xs text-slate-500 dark:bg-zinc-900 dark:text-zinc-400">
                当前无生效订阅（免费账号：基础对话不限次，额度窗口见上方）。
              </div>
            )}
          </div>
        )}
      </Modal>

      {/* 保存当前登录态弹框 */}
      <Modal open={dialog?.mode === 'save-login'} onClose={() => setDialog(null)} title="保存当前豆包登录态" size="lg">
        <div className="space-y-3">
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">账号 user_id</label>
            <input
              value={uidInput}
              onChange={(e) => setUidInput(e.target.value)}
              placeholder="自动探测失败时请手动输入"
              className="input font-mono"
            />
          </div>
          {(() => {
            const cur = accounts.find((a) => a.is_current);
            const mismatch = !!uidInput.trim() && !!cur && uidInput.trim() !== cur.user_id;
            return mismatch ? (
              <div className="rounded-lg border border-amber-300 bg-amber-50 px-3 py-2 text-xs text-amber-700 dark:border-amber-700 dark:bg-amber-500/10 dark:text-amber-300">
                ⚠ 检测到的 user_id 与「当前账号」标记（{cur.name}）不一致。若你刚切换/重新登录过豆包但客户端尚未重启，
                自动探测可能读到旧会话——请核对豆包里实际登录的账号后再保存，必要时手动修正 user_id。
              </div>
            ) : null;
          })()}
          <div>
            <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">别名（可选）</label>
            <input
              value={nameInput}
              onChange={(e) => setNameInput(e.target.value)}
              placeholder="如：工作号"
              className="input"
            />
          </div>
          <div className="rounded-lg bg-slate-50 p-3 text-xs text-slate-500 dark:bg-zinc-900 dark:text-zinc-400">
            保存时会先关闭豆包，将当前登录态白名单快照到该账号槽位后重启豆包。user_id 可在
            <span className="mx-1 font-mono">{publicConfigHint}</span>
            中查看。
          </div>
          <div className="flex justify-end gap-2">
            <button onClick={() => setDialog(null)} className="btn-outline">
              取消
            </button>
            <button onClick={() => void submitSaveLogin()} className="btn-primary">
              <Save size={15} /> 保存
            </button>
          </div>
        </div>
      </Modal>

      {/* 编辑别名 / 备注弹框 */}
      <Modal open={dialog?.mode === 'edit'} onClose={() => setDialog(null)} title="编辑账号信息" size="lg">
        {dialog?.mode === 'edit' && (
          <div className="space-y-3">
            <div className="font-mono text-xs text-slate-400">{dialog.userId}</div>
            <div>
              <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">别名</label>
              <input
                value={editName}
                onChange={(e) => setEditName(e.target.value)}
                placeholder={dialog.userId}
                className="input"
              />
            </div>
            <div>
              <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">备注</label>
              <textarea
                value={editNote}
                onChange={(e) => setEditNote(e.target.value)}
                rows={2}
                className="input resize-none"
              />
            </div>
            <div>
              <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">分组（共享分组体系，可跨应用复用）</label>
              <GroupSelect value={editGroupId} groups={groups} onChange={setEditGroupId} />
            </div>
            <div>
              <label className="mb-1 block text-xs text-slate-500 dark:text-zinc-400">
                会话凭证 sessionid（代理自动回写，可手动修改）{credLoading ? ' · 完整凭证加载中…' : ''}
              </label>
              <input
                value={editSessionId}
                onChange={(e) => setEditSessionId(e.target.value)}
                disabled={credLoading}
                placeholder={credLoading ? '加载中…' : '启动代理登录豆包后自动写入；也可手动粘贴'}
                className="input font-mono text-xs"
              />
              <input
                value={editSidGuard}
                onChange={(e) => setEditSidGuard(e.target.value)}
                disabled={credLoading}
                placeholder={credLoading ? '加载中…' : 'sid_guard（格式 sid|创建时间|有效期|…，用于到期提醒）'}
                className="input mt-2 font-mono text-xs"
              />
              <input
                value={editTtwid}
                onChange={(e) => setEditTtwid(e.target.value)}
                disabled={credLoading}
                placeholder={credLoading ? '加载中…' : 'ttwid（设备级 Cookie，对话导出 API 必需；清空此处保存不会删除已存 ttwid）'}
                className="input mt-2 font-mono text-xs"
              />
              <div className="mt-2 rounded-lg border border-slate-200 p-2.5 dark:border-zinc-700">
                <button onClick={() => void doFillCaptured()} className="btn-outline !py-1 !text-xs">
                  从代理抓包自动填充
                </button>
                <p className="mt-1.5 text-xs leading-relaxed text-slate-500 dark:text-zinc-400">
                  通常无需手动操作：代理开启且豆包流量经过代理时，凭证会<b>自动回写到当前登录账号</b>。
                  也可手动：① 顶栏「启动代理」→ ② 浏览器开启系统代理，登录网页版
                  <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">doubao.com</code>
                  → ③ 回到这里点上方按钮填入。
                </p>
              </div>
              <p className="mt-1 text-xs text-slate-400">
                凭证等同密码，仅存本地。清空 sessionid 与 sid_guard 后保存即删除该账号凭证（ttwid 仅在非空时更新）。
              </p>
              {credLoadFailed && (
                <div className="mt-2 rounded-lg border border-amber-300 bg-amber-50 px-3 py-2 text-xs font-medium text-amber-700 dark:border-amber-700 dark:bg-amber-500/10 dark:text-amber-300">
                  ⚠ 凭证读取失败，为防误清空本次不保存凭证
                </div>
              )}
            </div>
            <div className="flex justify-end gap-2">
              <button onClick={() => setDialog(null)} className="btn-outline">
                取消
              </button>
              <button
                onClick={() => void submitEdit()}
                className="btn-primary"
                disabled={credLoading || credLoadFailed}
              >
                保存
              </button>
            </div>
          </div>
        )}
      </Modal>

      {/* 删除账号确认弹框（禁 window.confirm，红线；原两次 confirm 合并为单次弹框确认） */}
      <Modal
        open={removeTarget != null}
        onClose={() => !removing && setRemoveTarget(null)}
        title="删除账号"
        footer={
          <>
            <button className="btn-outline" onClick={() => setRemoveTarget(null)} disabled={removing}>取消</button>
            <button className="btn-primary !bg-rose-600 hover:!bg-rose-500" onClick={() => void confirmRemove()} disabled={removing}>
              {removing ? '删除中…' : '确认删除'}
            </button>
          </>
        }
      >
        <div className="space-y-2 text-sm">
          <div>确定删除账号 <span className="font-mono">{removeTarget}</span>？将同时执行：</div>
          <ul className="ml-4 list-disc space-y-0.5 text-xs text-slate-500 dark:text-zinc-400">
            <li>移出账号池（清除别名 / 备注 / 凭证）</li>
            <li>删除快照文件（登录态不可恢复，再使用需重新登录）</li>
          </ul>
          <div className="rounded-lg bg-rose-50 p-3 text-xs font-medium text-rose-700 dark:bg-rose-500/10 dark:text-rose-300">
            ⚠ 该账号的登录态快照将被永久删除、无法恢复。
          </div>
        </div>
      </Modal>

      {/* 对话数据备份 / 恢复 / 导出确认弹框（禁 window.confirm，红线） */}
      <Modal
        open={chatConfirm != null}
        onClose={() => !chatConfirmBusy && setChatConfirm(null)}
        title={
          chatConfirm?.kind === 'backup'
            ? '备份对话数据'
            : chatConfirm?.kind === 'restore'
              ? '恢复对话数据'
              : '导出对话记录'
        }
        footer={
          <>
            <button className="btn-outline" onClick={() => setChatConfirm(null)} disabled={chatConfirmBusy}>取消</button>
            <button
              className={chatConfirm?.kind === 'restore' ? 'btn-primary !bg-amber-600 hover:!bg-amber-500' : 'btn-primary'}
              onClick={() => void runChatConfirm()}
              disabled={chatConfirmBusy}
            >
              {chatConfirmBusy
                ? '处理中…'
                : chatConfirm?.kind === 'backup'
                  ? '确认备份'
                  : chatConfirm?.kind === 'restore'
                    ? '确认恢复'
                    : '确认导出'}
            </button>
          </>
        }
      >
        {chatConfirm?.kind === 'backup' && (
          <div className="space-y-2 text-sm">
            <div>备份账号「{chatConfirm.account.name}」的对话数据（IndexedDB / DoubaoStorage）？</div>
            <div className="rounded-lg bg-slate-50 p-3 text-xs text-slate-500 dark:bg-zinc-900 dark:text-zinc-400">
              将自动关闭豆包 → 覆盖式备份到 data/doubao_chats/{chatConfirm.account.user_id}/ → 之后需重新打开豆包。
              对话正文保存在云端，本地备份的是客户端状态（换机/重装后恢复快照+登录即可同步对话）。
            </div>
          </div>
        )}
        {chatConfirm?.kind === 'restore' && (
          <div className="space-y-2 text-sm">
            <div>
              恢复账号「{chatConfirm.account.name}」的对话数据备份到本机豆包？
              {chatdataInfos[chatConfirm.account.user_id]?.backed_at
                ? `备份时间：${chatdataInfos[chatConfirm.account.user_id]?.backed_at}（${chatdataInfos[chatConfirm.account.user_id]?.files} 文件）`
                : ''}
            </div>
            <div className="rounded-lg bg-amber-50 p-3 text-xs text-amber-700 dark:bg-amber-500/10 dark:text-amber-300">
              将自动关闭豆包 → 回写备份内的 IndexedDB / DoubaoStorage → 重新打开豆包即生效。
            </div>
          </div>
        )}
        {chatConfirm?.kind === 'export' && (
          <div className="space-y-2 text-sm">
            <div>导出账号「{chatConfirm.account.name}」的对话记录？</div>
            <div className="rounded-lg bg-slate-50 p-3 text-xs text-slate-500 dark:bg-zinc-900 dark:text-zinc-400">
              将从豆包官方接口拉取最近会话与消息，生成 markdown + json 到 data/exports/。会话较多时需要一些时间。
            </div>
          </div>
        )}
      </Modal>

      {/* 分组管理弹框（复用共享 GroupsModal；豆包分组走共享分组体系） */}
      <GroupsModal
        open={groupOpen}
        onClose={() => setGroupOpen(false)}
        groups={groups}
        onCreate={async (name, color) => {
          try {
            await api.groups.create(name, color);
            setGroups(await api.groups.sharedList());
          } catch (err) {
            pushToast('error', `创建分组失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.groups.update(id, { name });
            setGroups(await api.groups.sharedList());
          } catch (err) {
            pushToast('error', `重命名失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.groups.update(id, { color });
            setGroups(await api.groups.sharedList());
          } catch (err) {
            pushToast('error', `改色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.groups.remove(id);
            if (chipFilter === id) setChipFilter('all');
            setGroups(await api.groups.sharedList());
            await reload();
          } catch (err) {
            pushToast('error', `删除分组失败：${String(err)}`);
            throw err;
          }
        }}
      />

      {/* 共享标签管理 + 账号标签编辑（跨池通用组件复用） */}
      <TagsModal
        open={tagsOpen}
        onClose={() => setTagsOpen(false)}
        tags={tagDefs}
        onCreate={async (name, color) => {
          try {
            await api.tags.create(name, color);
            setTagDefs(await api.tags.list());
          } catch (err) {
            pushToast('error', `创建标签失败：${String(err)}`);
            throw err;
          }
        }}
        onRename={async (id, name) => {
          try {
            await api.tags.update(id, { name });
            setTagDefs(await api.tags.list());
          } catch (err) {
            pushToast('error', `重命名失败：${String(err)}`);
            throw err;
          }
        }}
        onRecolor={async (id, color) => {
          try {
            await api.tags.update(id, { color });
            setTagDefs(await api.tags.list());
          } catch (err) {
            pushToast('error', `改色失败：${String(err)}`);
            throw err;
          }
        }}
        onDelete={async (id) => {
          try {
            await api.tags.remove(id);
            const [tds, tm] = await Promise.all([api.tags.list(), api.tags.map()]);
            setTagDefs(tds);
            setTagMap(tm);
          } catch (err) {
            pushToast('error', `删除标签失败：${String(err)}`);
            throw err;
          }
        }}
      />
      <AccountTagsEditModal
        open={tagEditTarget != null}
        onClose={() => setTagEditTarget(null)}
        accountName={tagEditTarget?.name || tagEditTarget?.user_id || ''}
        tags={tagDefs}
        selected={tagEditTarget ? (tagMap[tagEditTarget.user_id] ?? []) : []}
        onSave={async (ids) => {
          if (!tagEditTarget) return;
          try {
            await api.tags.setAccountTags(tagEditTarget.user_id, ids);
            setTagMap(await api.tags.map());
            pushToast('success', '标签已更新');
          } catch (err) {
            pushToast('error', `标签保存失败：${String(err)}`);
            throw err;
          }
        }}
      />

      {/* 使用帮助弹框 */}
      <DoubaoHelpModal open={helpOpen} onClose={() => setHelpOpen(false)} />
    </div>
  );
}

/** 豆包账号管理使用帮助（快照机制 / 保存 / 切换 / 保活 / 额度） */
function DoubaoHelpModal({ open, onClose }: { open: boolean; onClose: () => void }) {
  const platform = useAppStore((s) => s.platform);
  const publicConfigHint =
    platform === 'macos'
      ? '~/Library/Application Support/Doubao/public_config.json'
      : '%APPDATA%\\Doubao\\public_config.json';
  return (
    <Modal
      open={open}
      onClose={onClose}
      title="豆包账号管理使用帮助"
      size="lg"
      widthClass="max-w-[63rem]"
      bodyClass="max-h-[66.7vh] overflow-y-auto pr-1"
    >
      <div className="space-y-4 text-sm">
        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <Save size={15} className="text-amber-500" /> 保存当前登录态
          </h3>
          <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            在豆包中登录某个账号后，点击右上角「保存当前登录态」。系统会自动识别当前账号 user_id
            （读取 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">{publicConfigHint}</code>
            ，识别失败时可手动输入），然后关闭豆包 → 将登录核心文件白名单快照到
            <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">data/profiles_doubao/&lt;uid&gt;/</code>
            → 重新启动豆包。每个账号的登录态独立存储，互不干扰。
          </p>
          <p className="mt-1 text-xs font-medium text-amber-600 dark:text-amber-400">
            ⚠ 首次使用前，请先在豆包中登录目标账号，再点「保存当前登录态」创建快照。
          </p>
          <p className="mt-1 text-xs text-slate-500 dark:text-zinc-400">
            🛡 保存前双重预检：① 检测客户端 Cookies 中是否真的存在登录会话（sessionid），未登录/游客态时保存会被拒绝；
            ② 向豆包服务端探测当前会话是否仍有效——曾在客户端内退出登录过该账号时，服务端已吊销会话（快照文件却完好），
            此时保存会被拒绝，避免把「死会话」存进账号槽。弹框预填的 user_id 若与实际登录不符，请以豆包里实际登录的账号为准。
          </p>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <UserPlus size={15} className="text-amber-500" /> 添加多账号
          </h3>
          <ol className="ml-4 list-decimal space-y-1 text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            <li>豆包客户端<b>左下角头像</b> → 「<b>切换账号</b>」→ 「<b>添加账号</b>」，登录新的豆包账号（已登录过的账号会列在菜单中，直接点选即可切回）</li>
            <li>登录成功后回到本页点「保存当前登录态」——弹框会预填新账号的 user_id，确认后保存即完成收录</li>
            <li>重复上述步骤可添加多个账号；每个账号独立快照槽，互不干扰</li>
          </ol>
          <p className="mt-1 text-xs font-medium text-amber-600 dark:text-amber-400">
            ⚠ 添加/切换账号一律走「切换账号 → 添加账号」入口，<b>不要点「退出登录」</b>——退出登录会吊销该账号的服务端会话，
            此前保存的快照随之中毒（文件完好但会话已死，切换后必然未登录）。
          </p>
          <p className="mt-1 text-xs text-slate-500 dark:text-zinc-400">
            💡 若添加新账号后原账号会话被顶掉（切回后豆包未登录），在豆包中重新登录该账号 → 再保存一次登录态即可（一次性成本，
            之后账号轮换全走工具「切换」，不会再发生）。
          </p>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <LogIn size={15} className="text-amber-500" /> 切换账号流程
          </h3>
          <ol className="ml-4 list-decimal space-y-1 text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            <li>点击目标账号行的「切换」图标</li>
            <li>系统自动关闭豆包，并将当前登录态备份（原账号槽 + <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">last</code> 槽作为安全回退；被覆盖的旧快照保留为 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">&lt;账号&gt;.bak</code> 与 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">&lt;账号&gt;.bak2</code> 可回退两代，但不在列表中显示）</li>
            <li>恢复目标账号的快照（Cookies、Local State、Local Storage、saman 账号体系等）</li>
            <li>重新启动豆包，自动以目标账号登录</li>
          </ol>
          <p className="mt-1 text-xs font-medium text-amber-600 dark:text-amber-400">
            ⚠ 目标账号从未保存过登录态时，切换会被中止并提示「无快照」，请先保存该账号的登录态。
          </p>
          <p className="mt-1 text-xs text-slate-500 dark:text-zinc-400">
            🛡 切换前双重预检：① 防误覆盖——切换前系统会检测客户端实际登录账号，与标记不一致时（如豆包里手动重新登录过）只备份到
            last 槽、不回写原账号槽，避免把错误状态刷进账号快照；② 服务端会话探测——目标账号快照里的会话若已被服务端吊销
            （常见于曾在豆包客户端内退出登录该账号），切换会被中止并提示重新登录 + 重新保存，避免白切一场。
          </p>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <Rocket size={15} className="text-amber-500" /> 一键以账号打开
          </h3>
          <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            点击账号行的 <b>火箭图标</b>，一步完成「恢复该账号快照 → 启动豆包」，无需先切换再手动打开。
            代理运行中时会自动为豆包注入代理（流量走抓包，凭证自动回写）。切换前登录态仍会自动备份到
            <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">last</code>槽与原账号槽，可放心使用。
          </p>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <Timer size={15} className="text-amber-500" /> 会话保活
          </h3>
          <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            豆包会话约 30 天滑动续期：只要定期登录/联网使用就会自动延期。「立即保活」会启动豆包约 8
            秒完成会话刷新后关闭；也可在「环境配置」注册每日定时保活任务，无需人工干预。超过 25 天未保活时进入页面会提醒。
          </p>
          <p className="mt-1 text-xs font-medium text-amber-600 dark:text-amber-400">
            ⚠ 会话失效的最大毒源：在<b>豆包客户端内「退出登录」</b>。退出登录会让服务端吊销该账号的会话，
            此前保存的快照随之中毒（文件完好但会话已死，切换后必然未登录）。多账号请用「切换/添加账号」入口，
            并遵循下方双账号保活规程。
          </p>
          <p className="mt-1 text-xs text-slate-500 dark:text-zinc-400">
            📋 双账号保活规程：① 一次性建档——登录账号 A → 保存 A → 登录账号 B（用「切换/添加账号」入口）→ 保存 B；
            若 B 登录后 A 的会话被顶掉，重新登录 A 再保存一次即可。② 此后账号轮换<b>全部用工具的「切换」</b>，
            客户端内不再做任何登录/登出/账号切换——每次以某账号运行时会话自动续期，每次切走时最新登录态自动回写进该账号槽。
            ③ 某账号近 30 天未使用会自然过期，切过去用一次即续期。
          </p>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <ShieldCheck size={15} className="text-amber-500" /> 会话凭证（自动获取）
          </h3>
          <p className="text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            通常无需任何手动操作：顶栏「启动代理」后，豆包客户端 / 网页版的流量经过代理，工具会自动从
            Cookie 提取 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">sessionid / sid_guard</code>
            并回写到凭证归属的账号（本页每 20 秒检查一次，有变化才写入）。
            <b className="text-amber-600 dark:text-amber-400">
              代理只识别 sessionid 信息、只回写已入池账号，不会自动创建新账号
            </b>
            ——网页版浏览器或其他应用抓到的陌生会话会被跳过。新账号请登录豆包客户端后用「保存当前登录态」收录。
            编辑弹框中可查看、修改或清空凭证（清空后保存即删除）；凭证等同密码，仅存本地。
          </p>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <Coins size={15} className="text-amber-500" /> 会员额度与标识
          </h3>
          <ul className="ml-4 list-disc space-y-1 text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            <li>有会话凭证的账号进入本页后会<b>自动查询</b>一次会员额度，账号名后显示会员等级或「免费」标识。</li>
            <li><b>鼠标悬停账号名</b>可查看：额度状态（各额度条目余量）、会员等级、到期时间（免费账号无到期时间）。</li>
            <li>点击「额度」图标可手动刷新；额度接口已内置默认值（代理抓包实测固化），一般无需在「环境配置」修改。</li>
          </ul>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <Trash2 size={15} className="text-amber-500" /> 快照规则与删除说明
          </h3>
          <ul className="ml-4 list-disc space-y-1 text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            <li>每个账号只有<b>一个</b>快照槽（<code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">data/profiles_doubao/&lt;uid&gt;/</code>），重复保存即覆盖更新；<b>覆盖前旧快照自动挪到 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">&lt;uid&gt;.bak</code>（保留一代）</b>——若保存/切换后发现登录态异常，可手动用 .bak 目录覆盖回 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">&lt;uid&gt;/</code> 恢复。</li>
            <li>另有全局唯一的 <code className="rounded bg-slate-100 px-1 dark:bg-zinc-800">last</code> 槽：每次切换时自动存放"切换前正在使用的登录态"，下次切换会覆盖——只用于回退一步，防误覆盖。</li>
            <li><b>删除账号</b>会同时移出账号池记录（别名 / 备注 / 凭证）并删除该账号的快照文件，需经过两次确认，删除后该账号需重新登录才能再次使用。</li>
            <li><b>快照版本校验</b>：新快照自带版本元数据（schemaVersion + 豆包内核版本），恢复前自动校验完整性（leveldb 结构），豆包大版本升级后若快照不兼容会中止并提示重新保存；悬停「快照」列可查看版本信息。</li>
            <li><b>IndexedDB（对话历史等）</b>默认不纳入快照以控制体积；可在「环境配置 → 快照设置」开启后重新保存登录态，对话历史等完整状态将随账号迁移。</li>
          </ul>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <DatabaseBackup size={15} className="text-amber-500" /> 对话数据备份 / 恢复（独立于快照）
          </h3>
          <ul className="ml-4 list-disc space-y-1 text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            <li>点击账号行「<b>备份对话数据</b>」图标：自动关闭豆包 → 将本机的 IndexedDB / DoubaoStorage 客户端状态备份到
              <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">data/doubao_chats/&lt;uid&gt;/</code>（覆盖式，重复备份即更新）。</li>
            <li>「<b>恢复对话数据</b>」把该账号的备份回写本机豆包（同样自动先关豆包），适合重装系统 / 重装豆包 / 清理数据目录后快速还原。</li>
            <li className="font-medium text-amber-600 dark:text-amber-400">
              ⚠ 对话正文保存在豆包云端、跟账号走：本地备份的是客户端状态（会话列表缓存等），恢复后打开豆包会自动从云端同步完整对话记录。
            </li>
          </ul>
        </section>

        <section className="rounded-lg border border-slate-200 p-3 dark:border-zinc-700">
          <h3 className="mb-1 flex items-center gap-1.5 font-semibold">
            <Download size={15} className="text-amber-500" /> 对话记录导出（markdown / json）
          </h3>
          <ul className="ml-4 list-disc space-y-1 text-xs leading-relaxed text-slate-600 dark:text-zinc-300">
            <li>点击账号行「<b>导出对话</b>」图标：通过豆包官方接口拉取最近会话列表与逐会话消息，生成
              <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">doubao_chats_&lt;uid&gt;_时间.md</code>（可读版）与
              <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">.json</code>（结构化存档）到
              <code className="mx-1 rounded bg-slate-100 px-1 dark:bg-zinc-800">data/exports/</code>。</li>
            <li>需要账号已录入完整凭证（sessionid / sid_guard / <b>ttwid</b>）：开启代理后豆包流量经过代理即自动写入，ttwid 也可在编辑弹框手动粘贴。</li>
            <li>会话较多时导出需要一些时间（逐会话翻页拉取）；导出的文件仅存本地，注意妥善保管。</li>
          </ul>
        </section>
      </div>
    </Modal>
  );
}
