//! 敏感数据加密存储（Tauri Stronghold）。
//!
//! 设计：
//! - vault 快照 `conf/vault.stronghold` 权威保存各账号 jwt / refresh_token（按 uid 一条记录）；
//! - vault 主密码为随机 32 字节，存放在 `conf/vault_key.bin`，读取双格式自适应（issue #139）：
//!   `V2:`+64hex 文本（服务端 docker_main 格式，conf 目录共享场景）优先，
//!   否则按 Windows DPAPI blob 解密（仅本机当前用户可解）；
//!   新建文件默认 DPAPI；设置 `AIWORK_VAULT_SHARED=1` 时把已有 DPAPI 密钥一次性转换为
//!   V2: 文本以便与服务端共享 conf（代价：密钥明文 hex 落盘，显式开启方生效）；
//! - `checkin_accounts.json` 只保留占位（jwt/refresh_token 清空），其余字段（name/user_id 等）不动；
//! - 所有账号文件读写统一走 `load_accounts` / `save_accounts`：
//!   读：JSON 明文优先（更新鲜，如 MITM 新捕获）→ 否则从 vault 回填；
//!   写：非空凭据先写入 vault 并落盘快照 → JSON 占位化；
//!   vault 写失败时数据库保持原状并返回 Err（禁止明文落盘，也不销毁库中既有凭据——
//!   issue #153 修复 1）；
//! - Rust 签到直调后凭据全程内存传递（原 Python 脚本方案需写解密临时文件，已移除；
//!   启动清理逻辑保留，兜底清理旧版本残留的临时凭据文件）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::fs_utils;
use crate::models::AccountsFile;
use crate::state::AppState;
use tauri_plugin_stronghold::stronghold::Stronghold;

/// vault 单客户端路径（固定使用一个 client，简化存取）
const CLIENT_PATH: &[u8] = b"main";

/// 临时凭据文件名前缀（位于应用数据目录；启动时按此前缀清理残留）
const TEMP_ACCOUNTS_PREFIX: &str = "trae_checkin_accounts_";

/// 测试专用：vault 测试串行互斥守卫。
///
/// `VAULTS` 是进程级全局缓存，凡触碰它的测试（经 `load_accounts` /
/// `save_accounts` 等入口）都应显式持有本守卫串行执行——不依赖「凭据全空 +
/// 临时目录 pid 唯一」这类隐式前提。持锁至测试结束（guard 绑定到 `_guard`
/// 局部变量）。
#[cfg(test)]
pub(crate) fn vault_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 单账号凭据记录（vault 内 JSON 序列化存储）
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct SecretEntry {
    #[serde(default)]
    pub jwt: String,
    #[serde(default)]
    pub refresh_token: String,
}

/// 全局 vault 句柄缓存：按 data_dir 分条懒加载（生产单 data_dir 只有一条缓存，
/// 与旧「全局单例」行为一致；分条隔离让多 data_dir 场景——如单元测试各用临时目录——
/// 互不串库）。持有锁期间完成读写 + 快照落盘，串行化访问
static VAULTS: std::sync::LazyLock<Mutex<HashMap<PathBuf, Option<VaultHandle>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 缓存句柄 + 打开/最近一次本进程写盘时观察到的快照文件 mtime。
/// 他进程重写过快照（mtime 变化）→ 下次访问丢弃缓存重开：缓存里的 client 是
/// 陈旧状态，缺他进程新写的键（续期后的 refresh_token / 新账号凭据）——这是
/// 「跨进程丢失更新」（快照整文件覆盖写）的读侧防线（2026-11-24 实测事故：
/// 旧 GUI 进程陈旧 client save() 抹掉 18:47 新录入的 CodeArts 凭据）
struct VaultHandle {
    sh: Stronghold,
    disk_stamp: Option<std::time::SystemTime>,
}

fn snapshot_stamp(path: &Path) -> Option<std::time::SystemTime> {
    // 0 字节空快照（首启建文件后崩溃残留，审查修复 低-5）不得作为「快照已存在」
    // 依据：错配防护（issue #139）以 cur_stamp.is_some() 判定，若空文件返回
    // Some，首次创建路径 load_client 失败会被误判为「密钥与快照错配」而拒开，
    // 空残留反而永久卡死 vault——与 snapshot_has_data 同口径，空文件返回 None
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.len() > 0)
        .and_then(|m| m.modified().ok())
}

// ---------------- vault 写入跨进程互斥 ----------------
//
// mtime 重校验只解决「陈旧缓存读/写」；两个进程**同时**走「重校验→改→save」
// 仍会互相覆盖（都基于同一基线）。写序列全程持命名互斥体串行化：
// 后到者进锁时 mtime 已变 → 重开拿到对方键 → 再写自己的，互不吞键。
// 锁名 `Global\AIWorkAssistant.vault.save.{data_dir哈希前16}`（新增保护，
// 无历史命名兼容包袱；scope 单段点分——内核对象命名空间无目录层级）
// 注意：struct 本体必须随平台门控（impl/Drop 已是 cfg(windows)）——否则 macOS
// 侧 145 行同名定义 E0428 重复，Windows 编译排除 mac 块无法暴露
#[cfg(windows)]
struct VaultWriteGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    /// 仅占类型（零大小），使 windows 版 Self 不实现 Send——ReleaseMutex 须由
    /// 获得所有权的线程调用，跨线程释放静默失败（对齐 tasks 侧 CrossProcLock）
    #[cfg(windows)]
    _not_send: std::marker::PhantomData<*mut ()>,
}

#[cfg(windows)]
impl VaultWriteGuard {
    fn acquire(data_dir: &Path, wait_ms: u64) -> Result<Self, String> {
        use sha2::{Digest, Sha256};
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let mut h = Sha256::new();
        h.update(data_dir.to_string_lossy().as_bytes());
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let name: Vec<u16> = format!("Global\\AIWorkAssistant.vault.save.{}", &hex[..16])
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY：name 以 NUL 结尾；CreateMutexW 不拥有调用方内存
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!("vault 写锁创建失败（GetLastError={err}）"));
        }
        let wait = unsafe { WaitForSingleObject(handle, wait_ms as u32) };
        match wait {
            // ABANDONED = 前持有者进程死亡，锁已被系统释放：照常接管（写入幂等且
            // mtime 重校验会兜底一致性），不算失败
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self { handle, _not_send: std::marker::PhantomData }),
            WAIT_TIMEOUT => {
                unsafe { CloseHandle(handle) };
                Err("vault 写锁被其他进程长期持有（超时），本轮放弃写入".into())
            }
            code => {
                unsafe { CloseHandle(handle) };
                Err(format!("vault 写锁等待失败（wait=0x{code:08X}）"))
            }
        }
    }
}

#[cfg(windows)]
impl Drop for VaultWriteGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::ReleaseMutex;
        // SAFETY：handle 为本结构 acquire 成功时创建，Drop 前无人释放
        unsafe {
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}

/// macOS 实装：flock(2) 锁文件，对齐 Windows 命名 Mutex 的「进程崩溃由 OS 回收」
/// 语义（fd 关闭即自动释放）。锁文件 `data_dir/conf/vault.save.{hash16}`，hash16
/// 为 data_dir 短哈希。平台语义差异：flock 不可重入（同线程二次获取即 EWOULDBLOCK）；
/// vault 写路径均为单次 acquire→改→drop，无嵌套。
/// 审查 2026-12-01：csprng_fill/secret.rs 已有 macOS 实装，vault 写路径真实可达，
/// 原 no-op 占位会使「重校验→改→save」并发窗口在 mac 上互不串行化（陈旧 GUI 进程
/// save 可抹掉新录入凭据——2026-11-24 事故场景），故补实装而非占位。
#[cfg(target_os = "macos")]
struct VaultWriteGuard {
    /// 持有锁文件句柄：Drop 关闭 fd 即释放 flock
    _file: std::fs::File,
}

#[cfg(target_os = "macos")]
impl VaultWriteGuard {
    fn acquire(data_dir: &Path, wait_ms: u64) -> Result<Self, String> {
        use sha2::{Digest, Sha256};
        use std::os::unix::io::AsRawFd;
        let mut h = Sha256::new();
        h.update(data_dir.to_string_lossy().as_bytes());
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let lock_dir = data_dir.join("conf");
        std::fs::create_dir_all(&lock_dir)
            .map_err(|e| format!("vault 写锁目录创建失败（{}）", e))?;
        let path = lock_dir.join(format!("vault.save.{}", &hex[..16]));
        // truncate(false)：多进程并发打开同一锁文件，截断会互相破坏 fd 偏移语义
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&path)
            .map_err(|e| format!("vault 写锁文件创建失败（{}）", e))?;
        // 轮询至 deadline（wait_ms=0 仅试一次）
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock {
                return Err(format!("vault 写锁等待失败（{}）", err));
            }
            if std::time::Instant::now() >= deadline {
                return Err("vault 写锁被其他进程长期持有（超时），本轮放弃写入".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for VaultWriteGuard {
    fn drop(&mut self) {
        // flock 随 fd 关闭自动释放；显式 unlock 仅为对称语义
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// 其他平台占位（本项目仅 Windows/macOS 发布，保 CI 单测可编译）。
#[cfg(not(any(windows, target_os = "macos")))]
struct VaultWriteGuard;

#[cfg(not(any(windows, target_os = "macos")))]
impl VaultWriteGuard {
    fn acquire(_data_dir: &Path, _wait_ms: u64) -> Result<Self, String> {
        Ok(Self)
    }
}

// ---------------- DPAPI（Windows 数据保护 API） ----------------

#[cfg(windows)]
pub(crate) mod dpapi {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// DPAPI 加密（当前用户维度，CryptProtectData）
    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        unsafe {
            let input = CRYPT_INTEGER_BLOB {
                cbData: plain.len() as u32,
                pbData: plain.as_ptr() as *mut u8,
            };
            let mut out = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: std::ptr::null_mut(),
            };
            let ok = CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            );
            if ok == 0 {
                return Err("CryptProtectData 调用失败".into());
            }
            let data = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            Ok(data)
        }
    }

    /// DPAPI 解密（仅本机当前用户可解）
    pub fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
        unsafe {
            let input = CRYPT_INTEGER_BLOB {
                cbData: blob.len() as u32,
                pbData: blob.as_ptr() as *mut u8,
            };
            let mut out = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: std::ptr::null_mut(),
            };
            let ok = CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            );
            if ok == 0 {
                return Err("CryptUnprotectData 调用失败（数据可能来自其他用户/机器）".into());
            }
            let data = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            Ok(data)
        }
    }
}

// mac 构建下 protect/unprotect 无消费点（Qoder 域 mac 实装时启用，见下注）
#[cfg(not(windows))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod dpapi {
    // macOS 适配预留（2026-10-03）：Qoder 域直接消费点为 ide_store.rs 的
    // Chromium os_crypt 密钥解包（Local State encrypted_key "DPAPI" 前缀段）。
    // macOS 等价物 = Keychain generic password（service≈"Chromium Safe Storage"，
    // 需真机实测 Qoder 实际条目名），取回 16B 密钥后 AES-GCM 逻辑不变。
    // 建议：以同签名 unprotect 语义做一个 mac 模块供 ide_store 按 cfg 选择，
    // 或在 ide_store 内直接分支——本占位仅服务 vault 自身（stronghold 主密码
    // 不依赖 DPAPI，见 generate_password，macOS 走 stronghold 原生即可）
    pub fn protect(_plain: &[u8]) -> Result<Vec<u8>, String> {
        Err("vault 仅支持 Windows".into())
    }
    pub fn unprotect(_blob: &[u8]) -> Result<Vec<u8>, String> {
        Err("vault 仅支持 Windows".into())
    }
}

/// OS CSPRNG 填充（Windows=BCryptGenRandom 进程首选 RNG；mac/其他平台=uuid v4
/// 底层 getrandom CSPRNG，F-75 M0-0.4——macos_main 合并适配：main 预留的 Err 占位
/// 由 mac 实装替换）。失败直接返回 Err。
/// 审查 P2-4：**不允许任何弱熵回退路径**——CSPRNG 不可用属系统级故障，
/// 静默降级到可预测熵（时间/PID 哈希）等于密钥材料可被离线爆破，必须 fail-fast。
/// 供 vault 主密码生成与 Qoder 加密导出（salt/nonce）共用。
pub(crate) fn csprng_fill(dest: &mut [u8]) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        // 算法句柄传零值（等效 NULL）配合 BCRYPT_USE_SYSTEM_PREFERRED_RNG 使用进程首选 RNG
        let halg: windows_sys::Win32::Security::Cryptography::BCRYPT_ALG_HANDLE =
            unsafe { std::mem::zeroed() };
        // STATUS_SUCCESS == 0
        let status = unsafe {
            BCryptGenRandom(halg, dest.as_mut_ptr(), dest.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
        };
        if status != 0 {
            return Err(format!(
                "OS CSPRNG 不可用（BCryptGenRandom 失败 status=0x{status:08X}）：拒绝生成密钥材料"
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        // mac/其他平台：uuid v4（getrandom 熵源）逐 16 字节拼接填满（CSPRNG 恒成功，
        // Err 通道仅为签名兼容与未来平台扩展保留）
        let mut filled = 0usize;
        while filled < dest.len() {
            let bytes = uuid::Uuid::new_v4().into_bytes();
            let n = (dest.len() - filled).min(bytes.len());
            dest[filled..filled + n].copy_from_slice(&bytes[..n]);
            filled += n;
        }
        Ok(())
    }
}
/// 生成 32 字节随机主密码：熵源 = OS CSPRNG（经 [csprng_fill]，Windows=BCrypt /
/// mac=uuid v4 getrandom）。
/// 审查 P2-4：失败直接返回 Err 终止 vault 初始化（上层报错），删除旧实现的
/// 「RandomState + 高精度时间 + 进程 ID 经 SHA-256 压缩」弱熵兜底路径。
fn generate_password() -> Result<Vec<u8>, String> {
    let mut buf = [0u8; 32];
    csprng_fill(&mut buf)?;
    Ok(buf.to_vec())
}

/// vault 密钥文件 IO 错误映射（issue #153 修复 3，Windows 专属）：os error 448 =
/// ERROR_UNTRUSTED_MOUNT_POINT，典型场景是 conf 目录被改成了 Junction/目录联接
/// （如用户手工迁移目录），系统拒绝跨联接访问——给出可操作提示而不是裸 OS 码。
/// macos_main 合并适配：供 platform::secret Windows 分支复用（macOS 无 Junction 概念）
#[cfg(windows)]
pub(crate) fn vault_key_io_err(op: &str, path: &Path, e: std::io::Error) -> String {
    if e.raw_os_error() == Some(448) {
        return format!(
            "{op} vault 密钥失败（os error 448：不受信任的挂载点）——{} 可能位于 Junction/目录联接之下，Windows 拒绝跨联接访问。请将 conf 目录恢复为真实目录（删除联接、把内容移回原位）后重启应用",
            path.display()
        );
    }
    format!("{op} vault 密钥失败: {e}")
}

/// 读取（或首次生成）受保护的主密码（per-data_dir：主密码落 `<data_dir>/conf/`）。
/// 平台分派收口 `platform::secret`（F-75 M0-0.4）——
/// Windows 走 `conf/vault_key.bin` 双格式自适应（issue #139：`V2:`+64hex 文本优先、
/// DPAPI blob 回退；`AIWORK_VAULT_SHARED=1` 时一次性迁移 DPAPI→V2:，
/// 见 parse_v2_hex_text / parse_key_file / maybe_convert_to_v2）；
/// macOS 走 key file 主源（纯 hex，兼容读取 V2: 共享文件，共享模式开启时同样
/// 迁移为 V2:）+ Keychain 兜底（首启无条目 → 生成随机主密码写入，用户无感）。
/// 防御（macos_main 实测缺陷修复，全平台生效）：主密码源缺失但 vault 快照已存在时，
/// 静默重生成新密码会与既有密文永久失配（macOS Keychain 条目丢失 → 每次 save_accounts
/// 报 BadFileKey，凭据不可恢复且读路径静默降级为空 JWT）。此时必须显式报错，
/// 由用户决定重置 vault 或恢复密码源，绝不静默换钥。
/// 快照是否「实际存在」（含数据）：0 字节空快照视为不存在（审查修复 低-5：
/// 首启 `Stronghold::new` 先建文件、随后崩溃的残留——空文件不含任何 client，
/// 应按「首次创建」处理；若按存在判定，会被错配防护永久拒开，只能手工删文件恢复）。
fn snapshot_has_data(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

fn vault_password_at(data_dir: &Path) -> Result<Vec<u8>, String> {
    if let Some(pwd) = crate::platform::secret::load_vault_password_at(data_dir)? {
        return Ok(pwd);
    }
    let snapshot = data_dir.join("conf").join("vault.stronghold");
    if snapshot_has_data(&snapshot) {
        return Err(format!(
            "vault 主密码源缺失但快照已存在（{}），拒绝静默重生成密码；\
             若快照内凭据已全部失效，可备份后删除该文件重置 vault",
            snapshot.display()
        ));
    }
    let pwd = generate_password()?;
    crate::platform::secret::store_vault_password_at(data_dir, &pwd)?;
    Ok(pwd)
}

/// 解析 `V2:` + 64 位 hex 文本密钥（issue #139 服务端 docker_main 共享格式）。
/// 跨平台共用（macos_main 合并适配）：非 `V2:` 前缀返回 `Ok(None)`，由调用方
/// 回退到平台原生格式（Windows=DPAPI blob / macOS=纯 hex 文本）；
/// 带 `V2:` 前缀但格式非法返回 Err（长度/hex 字符校验，防多字节 char boundary panic）。
pub(crate) fn parse_v2_hex_text(text: &str) -> Result<Option<Vec<u8>>, String> {
    let Some(hex) = text.trim().strip_prefix("V2:") else {
        return Ok(None);
    };
    if hex.len() != 64 {
        return Err(format!(
            "vault 密钥格式异常（V2: 后期望 64 位 hex，实际 {hex_len} 字符）",
            hex_len = hex.len()
        ));
    }
    // hexdigit 全量校验：len() 是字节长度，多字节 UTF-8 字符可凑足 64 字节，
    // 直接按字节切片会在 char boundary 中间 panic；先统一收敛为友好 Err。
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "vault 密钥格式异常（V2: 后应为 64 位 ASCII hex，实际含非 hex 字符）".into(),
        );
    }
    let mut key = [0u8; 32];
    for i in 0..32 {
        key[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|e| format!("vault 密钥 hex 解码失败: {e}"))?;
    }
    Ok(Some(key.to_vec()))
}

/// 解析密钥文件（issue #139 双格式自适应，Windows 专属——macOS 由
/// platform::secret 组合 parse_v2_hex_text + 纯 hex 解析）：
/// - `V2:` 前缀 + 64 位 hex → 32 字节（服务端 docker_main 格式，conf 目录共享场景）；
/// - 其余内容按 DPAPI blob 解密（桌面版原生格式）。
/// 失败时区分两种格式分别报错，替代原先笼统的 CryptUnprotectData 提示。
#[cfg(windows)]
pub(crate) fn parse_key_file(raw: &[u8], path: &Path) -> Result<Vec<u8>, String> {
    let text = String::from_utf8_lossy(raw);
    match parse_v2_hex_text(&text)? {
        Some(key) => Ok(key),
        None => dpapi::unprotect(raw).map_err(|e| {
            format!(
                "vault 密钥解析失败（{}：既非 V2: 文本格式，也非本机可解的 DPAPI blob）: {e}",
                path.display()
            )
        }),
    }
}

/// 字节 → 小写 hex（V2: 密钥文件存储格式，与服务端 docker_main 一致）
pub(crate) fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 密钥文件原子写入（审查修复 中-1 / 低-3 共用）：同目录临时文件 + rename 原子替换。
/// 直接 `fs::write` 会先 truncate 原文件，写入中断（崩溃/断电）会留下
/// 「V2: + 残缺 hex」损坏密钥，Windows 无 Keychain 兜底 → vault 永久不可开；
/// rename 在同一文件系统内原子生效，任意时刻中断，原文件要么完好（旧格式仍可
/// 由平台原生路径解析）要么已是完整 V2: 文本。unix 下临时文件以 0600 创建
/// （mac key file 权限不变量，rename 后权限随临时文件）。
pub(crate) fn write_key_file_atomic(key_path: &Path, content: &str) -> Result<(), String> {
    let tmp_path = key_path.with_extension("bin.v2tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|e| format!("创建临时密钥文件失败: {e}"))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("写入临时密钥文件失败: {e}"))?;
        // rename 前确保持久化：中断残留的临时文件不影响原文件，但 rename 后
        // 必须保证内容完整（密钥文件是 vault 解密真值，宁可多一次 fsync）
        f.sync_all()
            .map_err(|e| format!("刷盘临时密钥文件失败: {e}"))?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp_path, content.as_bytes())
        .map_err(|e| format!("写入临时密钥文件失败: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp_path, key_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("原子替换密钥文件失败: {e}"));
    }
    Ok(())
}

/// 共享模式开关：环境变量 AIWORK_VAULT_SHARED（1/true，大小写不敏感，容忍首尾空白）
pub(crate) fn vault_shared_mode() -> bool {
    std::env::var("AIWORK_VAULT_SHARED")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false)
}

/// 共享模式一次性迁移（issue #139）：`AIWORK_VAULT_SHARED=1` 且文件当前为平台原生
/// 密钥格式（Windows=DPAPI blob / macOS=纯 hex 文本）时，就地重写为 `V2:` 文本格式，
/// 使 aiwork-server（docker_main）可读同一 conf 目录。跨平台共用（macos_main 合并
/// 适配：mac 纯 hex→V2: 镜像 main 在 Windows 的 DPAPI→V2: 语义，复用同一实现）。
/// 结果与失败均落日志；失败不阻断本次打开（下次启动重试）。
/// 注意：转换后密钥以明文 hex 落盘（Windows 失去 DPAPI 的「仅本机当前用户可解」
/// 保护；macOS 原生即为明文 hex，仅格式变化），由用户显式开启共享模式来接受该权衡。
pub(crate) fn maybe_convert_to_v2(key_path: &Path, blob: &[u8], pwd: &[u8], data_dir: &Path) {
    if !vault_shared_mode() {
        return;
    }
    convert_to_v2_impl(key_path, blob, pwd, data_dir);
}

/// 迁移核心（共享模式判定已由调用方 [maybe_convert_to_v2] 完成）。独立函数便于
/// 测试参数注入，避免单测触碰进程级全局环境变量（审查修复 中-2：env 并行竞争
/// + panic 泄漏面）。pub(crate) 供 platform::secret 测试直调。
pub(crate) fn convert_to_v2_impl(key_path: &Path, blob: &[u8], pwd: &[u8], data_dir: &Path) {
    if String::from_utf8_lossy(blob).trim().starts_with("V2:") {
        return; // 已是 V2: 文本，无需转换
    }
    let content = format!("V2:{}", bytes_to_hex(pwd));
    match write_key_file_atomic(key_path, &content) {
        // 审查修复（信息-7）：措辞不再硬编码「DPAPI blob」——mac 纯 hex 场景
        // 走同一路径，按来源无关的通用措辞描述
        Ok(()) => fs_utils::app_log(
            data_dir,
            "vault: AIWORK_VAULT_SHARED 已开启，vault_key.bin 已迁移为 V2: 文本格式（可与 aiwork-server 共享 conf；密钥现为明文 hex，注意目录访问控制）",
        ),
        Err(e) => fs_utils::app_log(
            data_dir,
            &format!("vault: vault_key.bin 转换 V2: 写入失败（下次启动重试）: {e}"),
        ),
    }
}

/// 打开（并缓存）data_dir 对应的 vault，然后在持锁状态下执行 `f(sh)`。
/// `write=true` 标记写路径：进锁前先取跨进程写互斥（防并发覆盖），save 成功后
/// 记录新 mtime。首次调用时加载快照或创建新 client；主密码/快照打开失败保留
/// None 条目待下次重试。
fn with_open<T>(
    data_dir: &Path,
    write: bool,
    f: impl FnOnce(&Stronghold) -> Result<T, String>,
) -> Result<T, String> {
    // 写路径先拿跨进程互斥再进 VAULTS 临界区（锁序：vaultsave → VAULTS，
    // 无反向获取路径，不成环）
    let _write_guard = if write {
        Some(VaultWriteGuard::acquire(data_dir, 10_000)?)
    } else {
        None
    };
    // 锁中毒恢复：另一线程在持锁期间 panic 毒化锁时，直接恢复内部数据继续使用，
    // 而不是让「vault 锁已被毒化」错误在所有后续调用上永久传播
    let mut guard = VAULTS.lock().unwrap_or_else(|e| e.into_inner());
    let path = data_dir.join("conf").join("vault.stronghold");
    // 快照存在性必须在 Stronghold::new 之前判定（new 可能立即创建空快照文件）
    let cur_stamp = snapshot_stamp(&path);
    let entry = guard.entry(data_dir.to_path_buf()).or_insert(None);
    if let Some(h) = entry {
        if h.disk_stamp != cur_stamp {
            // 他进程重写过快照：缓存的是陈旧 client，缺他进程新写的键。
            // 丢弃重开（读侧也重载——陈旧读会让 ensure_fresh 拿到已消耗的
            // refresh_token，与写侧覆盖同等致命）
            crate::fs_utils::app_log_once(
                data_dir,
                &format!("{}|snapshot-reload", data_dir.display()),
                "[vault] 快照已被其他进程更新，缓存已重载（检测到多进程并发访问 vault）",
            );
            *entry = None;
        }
    }
    if entry.is_none() {
        let conf = data_dir.join("conf");
        let _ = std::fs::create_dir_all(&conf);
        let path = conf.join("vault.stronghold");
        // 快照存在性必须在 Stronghold::new 之前判定（new 可能立即创建空快照文件）；
        // 0 字节空快照（首启建文件后崩溃残留）视为不存在，按首次创建处理（审查修复 低-5）
        let snapshot_exists = snapshot_has_data(&path);
        if !snapshot_exists && path.exists() {
            // 空残留文件会让 Stronghold::new 报「invalid file not a snapshot」，
            // 先行删除（0 字节不含任何数据，无凭据丢失风险），让 new 全新创建
            let _ = std::fs::remove_file(&path);
        }
        let password = vault_password_at(data_dir)?;
        let sh = Stronghold::new(&path, password).map_err(|e| format!("打开 vault 失败: {e}"))?;
        // 快照数据不会自动进入 clients map，必须显式 load_client（见单元测试 stronghold_快照往返）；
        // 仅当快照中不存在该 client（首次创建）时才新建，防止空 client 覆盖已有快照导致凭据丢失。
        // 密钥/快照错配防护（issue #139）：快照存在但 load_client 失败，大概率是 vault_key.bin
        // 与快照不匹配（如共享迁移期间替换过密钥）——拒绝打开，禁止空 client 经 save() 覆盖原快照
        if sh.load_client(CLIENT_PATH.to_vec()).is_err() {
            if cur_stamp.is_some() {
                return Err(format!(
                    "vault 快照已存在但 client 加载失败（{}）：大概率 vault_key.bin 与快照不匹配（如迁移期间替换过密钥）。已拒绝打开，防止空 client 覆盖快照；请恢复匹配的密钥或快照备份",
                    path.display()
                ));
            }
            sh.create_client(CLIENT_PATH.to_vec())
                .map_err(|e| format!("创建 vault client 失败: {e}"))?;
        }
        *entry = Some(VaultHandle { sh, disk_stamp: cur_stamp });
    }
    let result = f(&entry.as_ref().expect("with_open: 条目刚初始化必有句柄").sh);
    match result {
        Ok(v) => {
            if write {
                // 本进程刚重写快照：记录新 mtime，省掉下一次访问的必要重载。
                // 全程持写锁，stat 与 save 之间不会有他进程插入写盘
                if let Some(h) = entry.as_mut() {
                    h.disk_stamp = snapshot_stamp(&path);
                }
            }
            Ok(v)
        }
        Err(e) => {
            // 失败即弃缓存：client 状态可能已被改了一半（insert 成功 save 失败），
            // 下次访问强制重开拿到权威磁盘状态
            *entry = None;
            Err(e)
        }
    }
}

/// 写路径统一入口：跨进程写互斥 + mtime 重校验 + 快照落盘串行化。
/// 所有会 `sh.save()` 的调用（ns_set / ns_remove / Trae 家族账号凭据写删）必须走此入口
fn with_open_write<T>(
    data_dir: &Path,
    f: impl FnOnce(&Stronghold) -> Result<T, String>,
) -> Result<T, String> {
    with_open(data_dir, true, f)
}

// ---------------- 通用命名空间凭证（WB / Qoder / 豆包等非 Trae 家族） ----------------
//
// 设计（审查 P0-1 凭证收敛）：Trae 家族凭据长期走 Stronghold + DPAPI，而 wb_tokens /
// qoder_tokens / doubao_accounts 表为 SQLite 明文行——本节提供按 (namespace, key)
// 寻址的通用加密存储，供上述家族把 token / sessionid 等敏感字段收敛进同一 vault。
// key 编码 `ns:<ns>:<key>`，与 Trae 账号裸 uid key 天然隔离（uid 不含冒号前缀）。

fn ns_vault_key(ns: &str, key: &str) -> Vec<u8> {
    format!("ns:{ns}:{key}").into_bytes()
}

/// 探测 vault 当前是否可用（issue #153 修复 2）：不读写任何真实记录，验证
/// 打开+取 client+store 读路径畅通。用于调用方区分「vault 系统性故障」与「确实无凭证」——
/// ns_get 对两者都返回 None（fail-secure），凭证消费方（如 ensure_fresh）
/// 借此把故障期误判为 no_credential 的情况识别出来，避免触发永久禁用等
/// 不可自愈的下游处置。
pub fn available(data_dir: &Path) -> bool {
    with_open(data_dir, false, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        // 审查修复（M）：with_open 成功一次后永久缓存句柄，此后若 store 读路径
        // 异常，仅查 get_client 会恒 true 而 ns_get fail-secure 返 None，消费方
        // 仍会误判 no_credential——追加一次空 key 读探测（必未命中、不触任何
        // 真实记录），把「打开后故障」同样暴露为不可用，堵住残余缺口
        client
            .store()
            .get(&ns_vault_key("__probe__", "__probe__"))
            .map(|_| ())
            .map_err(|e| format!("vault store 读探测失败: {e}"))
    })
    .is_ok()
}

/// 读取命名空间凭证（vault 不可用 / 记录缺失 / 解析失败均返回 None，fail-secure）。
/// 系统性故障（DPAPI/快照/锁）与「无凭证」在返回值上不可区分——错误先落日志
/// 留排查线索再回退 None（审查修复：读取侧原完全静默，vault 故障表现为
/// 「全体掉线」且无线索）
pub fn ns_get(data_dir: &Path, ns: &str, key: &str) -> Option<serde_json::Value> {
    if ns.is_empty() || key.is_empty() {
        return None;
    }
    with_open(data_dir, false, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        match client.store().get(&ns_vault_key(ns, key)).map_err(|e| format!("vault 读取失败: {e}"))? {
            Some(v) => {
                serde_json::from_slice(&v).map(Some).map_err(|e| format!("凭证解析失败: {e}"))
            }
            None => Ok(None),
        }
    })
    .inspect_err(|e| {
        // 去重 key 拼错误归类（审查 Low 修复）：同 ns:key 先后出现不同错误时
        // 各留首条（对齐原 log_once「同消息同 key」语义），而非吞掉错误变化
        let e_kind = match e {
            e if e.contains("os error") || e.contains("IO") => "io",
            e if e.contains("解析") || e.contains("格式") => "parse",
            _ => "other",
        };
        crate::fs_utils::app_log_once(
            data_dir,
            &format!("{}|ns_get|{ns}|{key}|{e_kind}", data_dir.display()),
            &format!("[vault] ns_get {ns}:{key} 失败: {e}"),
        );
    })
    .ok()
    .flatten()
}

/// 严格版命名空间凭证读取（2026-12 审查，对齐 kv_get_raw_checked 三态范式）：
/// 区分「无键（Ok(None)）」与「读失败（Err）」——ns_get 内部 .ok() 把两者合并为
/// None。凡「None 会触发删除/清空写」的调用点（如豆包 save_pool 清除分支）必须用
/// 本版本：vault 瞬时故障时把「读失败」当「无凭证」会把真实存在的凭证误删。
pub fn ns_get_checked(
    data_dir: &Path,
    ns: &str,
    key: &str,
) -> Result<Option<serde_json::Value>, String> {
    if ns.is_empty() || key.is_empty() {
        return Ok(None);
    }
    with_open(data_dir, false, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        match client.store().get(&ns_vault_key(ns, key)).map_err(|e| format!("vault 读取失败: {e}"))? {
            Some(v) => {
                serde_json::from_slice(&v).map(Some).map_err(|e| format!("凭证解析失败: {e}"))
            }
            None => Ok(None),
        }
    })
}

/// 写入命名空间凭证 + 快照落盘。失败返回 Err（调用方对齐 Trae 红线：
/// 禁止在 vault 写失败时把明文落库，应只落占位并报错）。
pub fn ns_set(data_dir: &Path, ns: &str, key: &str, v: &serde_json::Value) -> Result<(), String> {
    if ns.is_empty() || key.is_empty() {
        return Err("命名空间凭证 key 为空".into());
    }
    with_open_write(data_dir, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        let value = serde_json::to_vec(v).map_err(|e| format!("凭证序列化失败: {e}"))?;
        client
            .store()
            .insert(ns_vault_key(ns, key), value, None)
            .map_err(|e| format!("vault 写入失败: {e}"))?;
        sh.save().map_err(|e| format!("vault 快照落盘失败: {e}"))
    })
}

/// 删除命名空间凭证（失败仅日志，不阻断上层删除流程——残留加密记录无碍安全）
pub fn ns_remove(data_dir: &Path, ns: &str, key: &str) {
    let result = with_open_write(data_dir, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        client
            .store()
            .delete(&ns_vault_key(ns, key))
            .map_err(|e| format!("vault 删除失败: {e}"))?;
        sh.save().map_err(|e| format!("vault 快照落盘失败: {e}"))
    });
    if let Err(e) = result {
        fs_utils::app_log(data_dir, &format!("vault: 删除 {ns}:{key} 凭证失败（残留加密记录无碍安全）: {e}"));
    }
}

/// 豆包代理抓包凭证快照读取（审查 P2 收敛配套）：优先 vault ns `doubao_captured`
/// （handler.rs 写入点已收敛至此），未命中回退旧 kv `doubao_captured_credentials`
/// 一次——兼容「应用升级后尚未重启、迁移未执行」场景下读取方仍能拿到快照；
/// 再未命中回退 3.7.1 旧 vault ns `doubao`/`captured`（b1531f5 引入时的命名，
/// 当时的迁移已把明文 kv 搬进去并删除——只回退 kv 会漏掉这批用户，审查 Medium
/// 断代修复），命中即自愈搬迁到新 ns 并清理旧条目（搬迁失败仍返回旧值不丢凭证，
/// 下次读取重试）。两处皆无返回 None。历史明文 kv 由 [migrate_ns_on_startup] ④
/// 迁入 vault 后清空。
/// 消费方：commands/doubao.rs（read_captured_uid / doubao_captured_credential /
/// doubao_credential_auto_apply）与 tasks/doubao_chats.rs（detect_uid）共 4 处。
pub fn doubao_captured_get(data_dir: &Path) -> Option<serde_json::Value> {
    if let Some(v) = ns_get(data_dir, "doubao_captured", "credentials") {
        return Some(v);
    }
    if let Some(v) = ns_get(data_dir, "doubao", "captured") {
        match ns_set(data_dir, "doubao_captured", "credentials", &v) {
            Ok(()) => {
                ns_remove(data_dir, "doubao", "captured");
                fs_utils::app_log(
                    data_dir,
                    "vault: 豆包抓包凭证已从旧 ns doubao/captured 搬迁至 doubao_captured/credentials",
                );
            }
            Err(e) => crate::fs_utils::app_log_once(
                data_dir,
                // 去重 key 拼错误归类（审查 Low 修复）：不同错误文本各留首条
                &format!("{}|vault|migrate|{}", data_dir.display(), if e.contains("锁") { "lock" } else { "other" }),
                &format!("vault: 豆包抓包凭证旧 ns 搬迁失败（保留旧条目，下次读取重试）: {e}"),
            ),
        }
        return Some(v);
    }
    let v: serde_json::Value = crate::store::db(data_dir).kv_get("doubao_captured_credentials");
    if v.is_null() {
        None
    } else {
        Some(v)
    }
}

// ---------------- 公共 API ----------------

/// vault 打开失败的去重日志标记：读路径调用极频繁，仅首条降级写日志，
/// 恢复成功后复位（避免诊断盲区——本机曾因该静默降级整晚 401 无从定位）
static VAULT_DEGRADED_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 从磁盘加载账号文件，并从 vault 回填占位账号的明文凭据（仅内存，不落明文盘）。
/// JSON 中已有的明文凭据优先（更新鲜，例如 MITM 新捕获，待下次保存迁移进 vault）。
pub fn load_accounts(state: &AppState) -> AccountsFile {
    // SQLite 化（P3）：checkin_accounts.json → accounts 表（行保序、user_id 可空）
    let mut file: AccountsFile = crate::store::docs::accounts_load(&crate::store::db(&state.data_dir));
    // vault 不可用：降级返回 JSON 原样（占位 jwt 视为空，上层自行报错）；
    // 降级去重日志（macos_main 保留项）：读路径调用极频繁，仅首条落日志，
    // 恢复成功后复位（避免诊断盲区——本机曾因该静默降级整晚 401 无从定位）
    match with_open(&state.data_dir, false, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        for a in file.accounts.iter_mut() {
            let Some(uid) = a.user_id.as_deref().filter(|u| !u.is_empty()) else {
                continue;
            };
            if let Ok(Some(v)) = client.store().get(uid.as_bytes()) {
                if let Ok(entry) = serde_json::from_slice::<SecretEntry>(&v) {
                    // JWT：JSON 明文优先（更新鲜，如 MITM 新捕获），无明文才回填 vault
                    if a.jwt.trim().is_empty() && !entry.jwt.is_empty() {
                        a.jwt = entry.jwt;
                    }
                    // RT：与 JWT 独立判断——JSON 无明文即回填 vault（trim 口径与 JWT 一致）。
                    // 不能因 JWT 有捕获明文就 continue 跳过整个账号，否则代理捕获
                    // 写回明文 JWT 后，OAuth 登录拿到的 vault RT 永远回填不上，
                    // 账号会恒显「无 Refresh」（2026-10-11 实测）
                    if a.refresh_token
                        .as_deref()
                        .map_or(true, |s| s.trim().is_empty())
                        && !entry.refresh_token.is_empty()
                    {
                        a.refresh_token = Some(entry.refresh_token);
                    }
                }
            }
        }
        Ok(())
    }) {
        Ok(()) => {
            use std::sync::atomic::Ordering;
            VAULT_DEGRADED_LOGGED.store(false, Ordering::Relaxed);
        }
        Err(reason) => {
            use std::sync::atomic::Ordering;
            if !VAULT_DEGRADED_LOGGED.swap(true, Ordering::Relaxed) {
                fs_utils::app_log(
                    &state.data_dir,
                    &format!("vault 不可用：账号凭据读取降级为空 JWT（后续同类错误不再重复记录）: {reason}"),
                );
            }
        }
    }
    file
}

/// 保存账号文件：非空凭据写入 vault（字段级合并）并落盘快照，JSON 占位化。
/// vault 写失败时**禁止明文落盘**（审查 P1）且**数据库保持原状**（issue #153 修复 1）：
/// 原实现「wipe 占位 + 落库」会在 vault 故障（如 os error 448）时当场销毁库中既有的
/// 明文凭据（启动迁移场景）且无处恢复；现改为不落库直接返回 Err——迁移场景明文
/// 保留在库中待 vault 修复后下次启动重试收敛，常规场景本次更新仅存内存
/// （含非凭据字段如刷新失败计数——故障期内这类轻量状态不落库属 #153 设计取舍：
/// 宁丢计数不毁凭据）。注意：仅成功路径会就地清空调用方结构体中的 jwt / refresh_token 字段。
pub fn save_accounts(state: &AppState, accounts: &mut AccountsFile) -> Result<(), String> {
    match write_vault_secrets(state, accounts) {
        Ok(()) => {
            // vault 已持久化 → 落库占位（明文唯一驻留地是 vault）
            wipe_placeholders(accounts);
            crate::store::docs::accounts_save(&crate::store::db(&state.data_dir), accounts)?;
            Ok(())
        }
        Err(reason) => {
            fs_utils::app_log(
                &state.data_dir,
                &format!("vault 写入失败，数据库未改动（凭据未持久化，禁止明文落库）: {reason}"),
            );
            Err(format!(
                "加密存储失败，数据库未改动，凭据未持久化（vault 错误: {reason}）"
            ))
        }
    }
}

/// 将账号结构体中的明文凭据占位化（清空 jwt / refresh_token）
fn wipe_placeholders(accounts: &mut AccountsFile) {
    for a in accounts.accounts.iter_mut() {
        if a.user_id.as_deref().map_or(false, |u| !u.is_empty()) {
            a.jwt.clear();
            a.refresh_token = None;
        }
    }
}

/// 把非空凭据写入 vault：读旧值做字段级合并（防止空字段覆盖 vault 中的有效值），最后快照落盘
fn write_vault_secrets(state: &AppState, accounts: &AccountsFile) -> Result<(), String> {
    with_open_write(&state.data_dir, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        let mut count = 0usize;
        for a in &accounts.accounts {
            let Some(uid) = a.user_id.as_deref().filter(|u| !u.is_empty()) else {
                continue;
            };
            let jwt_new = a.jwt.trim();
            let rt_new = a.refresh_token.as_deref().unwrap_or("").trim();
            if jwt_new.is_empty() && rt_new.is_empty() {
                continue; // 占位账号无凭据可写
            }
            let entry = merge_entry(
                client
                    .store()
                    .get(uid.as_bytes())
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::from_slice::<SecretEntry>(&v).ok()),
                jwt_new,
                rt_new,
            );
            let value = serde_json::to_vec(&entry).map_err(|e| format!("凭据序列化失败: {e}"))?;
            client
                .store()
                .insert(uid.as_bytes().to_vec(), value, None)
                .map_err(|e| format!("vault 写入失败: {e}"))?;
            count += 1;
        }
        sh.save().map_err(|e| format!("vault 快照落盘失败: {e}"))?;
        if count > 0 {
            fs_utils::app_log(
                &state.data_dir,
                &format!("vault: 已加密写入 {count} 个账号凭据"),
            );
        }
        Ok(())
    })
}

/// 字段级合并：新值非空才覆盖（纯函数，便于单测）
fn merge_entry(existing: Option<SecretEntry>, jwt_new: &str, rt_new: &str) -> SecretEntry {
    let mut entry = existing.unwrap_or_default();
    if !jwt_new.is_empty() {
        entry.jwt = jwt_new.to_string();
    }
    if !rt_new.is_empty() {
        entry.refresh_token = rt_new.to_string();
    }
    entry
}

/// 删除账号时同步清理 vault 记录（失败仅记录，不阻断账号删除）
pub fn remove_secret(state: &AppState, uid: &str) {
    let result = with_open_write(&state.data_dir, |sh| {
        let client = sh
            .get_client(CLIENT_PATH.to_vec())
            .map_err(|e| format!("获取 vault client 失败: {e}"))?;
        client
            .store()
            .delete(uid.as_bytes())
            .map_err(|e| format!("vault 删除失败: {e}"))?;
        sh.save().map_err(|e| format!("vault 快照落盘失败: {e}"))
    });
    match result {
        Ok(()) => fs_utils::app_log(&state.data_dir, &format!("vault: 已删除账号 {uid} 的凭据记录")),
        Err(e) => fs_utils::app_log(
            &state.data_dir,
            &format!("vault: 删除账号 {uid} 凭据失败（残留记录无碍安全）: {e}"),
        ),
    }
}

/// 启动时幂等迁移：库中明文 jwt / refresh_token → vault，随后占位化。
/// （SQLite 化 P4：原读 checkin_accounts.json，现读 accounts 表——main.rs 已调整为
/// store 迁移先于本函数，JSON 导入的明文凭据在此收敛进 vault 并从库中抹除。）
/// 失败不阻断启动（下次启动重试；vault 异常时 save_accounts 不落库直接返回 Err，
/// 库中明文保留待 vault 修复后重试收敛，issue #153）。
pub fn migrate_on_startup(state: &AppState) {
    let raw: AccountsFile = crate::store::docs::accounts_load(&crate::store::db(&state.data_dir));
    let plaintext = raw
        .accounts
        .iter()
        .filter(|a| {
            !a.jwt.trim().is_empty() || a.refresh_token.as_deref().map_or(false, |s| !s.is_empty())
        })
        .count();
    if plaintext == 0 {
        return; // 无明文凭据，幂等退出
    }
    let mut accounts = load_accounts(state);
    match save_accounts(state, &mut accounts) {
        Ok(()) => fs_utils::app_log(
            &state.data_dir,
            &format!("启动迁移: 已将 {plaintext} 个账号的明文凭据加密写入 vault"),
        ),
        Err(e) => fs_utils::app_log(
            &state.data_dir,
            &format!("启动迁移: 写入 vault 失败（数据库未改动，明文保留待下次启动重试）: {e}"),
        ),
    }
}

/// 启动时幂等迁移（审查 P0-1 凭证收敛）：WB / Qoder token store 与豆包账号池中的
/// 明文凭证（access_token / refresh_token / pat / machine_token / sessionid / sid_guard /
/// ttwid）→ vault（Stronghold + DPAPI），SQLite 行占位化。失败不阻断启动（下次启动重试；
/// 运行时读写路径已全部 secure 化，明文只会在 JSON→SQLite 一次性迁移后短暂存在）。
pub fn migrate_ns_on_startup(state: &AppState) {
    // ① WB token store（wb_tokens 表）
    {
        let store = crate::store::docs::wb_token_store_load(&crate::store::db(&state.data_dir));
        let plain: Vec<(String, serde_json::Value)> = store
            .get("tokens")
            .and_then(|t| t.as_object())
            .map(|tokens| {
                tokens
                    .iter()
                    .filter(|(_, rec)| {
                        ["access_token", "accessToken", "refresh_token", "refreshToken"]
                            .iter()
                            .any(|k| {
                                rec.get(k)
                                    .and_then(|v| v.as_str())
                                    .map_or(false, |s| !s.is_empty())
                            })
                    })
                    .map(|(id, rec)| (id.clone(), rec.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if !plain.is_empty() {
            let mut ok = 0usize;
            for (id, rec) in &plain {
                match crate::tasks::wb_common::token_store_upsert_secure(&state.data_dir, id, rec)
                {
                    Ok(()) => ok += 1,
                    Err(e) => fs_utils::app_log(
                        &state.data_dir,
                        &format!(
                            "启动迁移: WB 账号 {id} 凭证入 vault 失败（数据库未改动，明文保留待重试）: {e}"
                        ),
                    ),
                }
            }
            fs_utils::app_log(
                &state.data_dir,
                &format!(
                    "启动迁移: 已将 {ok}/{} 个 WB 账号的明文凭证加密写入 vault",
                    plain.len()
                ),
            );
        }
    }
    // ② Qoder token store（qoder_tokens 表）
    match crate::tasks::qoder_common::migrate_token_store(state) {
        Ok(n) if n > 0 => fs_utils::app_log(
            &state.data_dir,
            &format!("启动迁移: 已将 {n} 个 Qoder 账号的明文凭证加密写入 vault"),
        ),
        Ok(_) => {}
        Err(e) => fs_utils::app_log(
            &state.data_dir,
            &format!("启动迁移: Qoder 凭证入 vault 失败（数据库未改动，明文保留待重试）: {e}"),
        ),
    }
    // ②-b CodeArts token store（codearts_tokens 表；AK/SK 明文挪入 vault）
    if let Err(e) = crate::tasks::codearts_common::migrate_token_store(&state.data_dir) {
        fs_utils::app_log(
            &state.data_dir,
            &format!("启动迁移: CodeArts 凭证入 vault 失败（数据库未改动，明文保留待重试）: {e}"),
        );
    }
    // ③ 豆包账号池（doubao_accounts 表）
    {
        // 读-改-写互斥：load→save 持池锁，防启动迁移与并发写方互踩
        let _guard = state.doubao_pool_lock.lock().unwrap_or_else(|e| e.into_inner());
        // 明文计数用原始 DB 读口径（vault.rs 迁移判定键）：仅明文残留的账号才需要
        // 入 vault——若用回填版计数，vault 有凭证的账号每次启动都会全池 save_pool
        // 写放大
        let pool_raw = crate::store::docs::doubao_pool_load(&crate::store::db(&state.data_dir));
        let plain = pool_raw
            .accounts
            .iter()
            .filter(|a| {
                [a.session_id.as_deref(), a.sid_guard.as_deref(), a.ttwid.as_deref()]
                    .iter()
                    .any(|v| v.map_or(false, |s| !s.is_empty()))
            })
            .count();
        if plain > 0 {
            // save_pool 必须传 load_pool 回填版池（vault 值已回填）：save_pool 现带
            // 清除分支（DB 值空而 vault 有键时删 vault 键），原始 DB 读池（凭证全是
            // None 占位）会让清除分支把**已收敛账号**的 vault 凭证误删——回归教训
            let pool = crate::commands::doubao::load_pool(state);
            match crate::commands::doubao::save_pool(state, &pool) {
                Ok(()) => fs_utils::app_log(
                    &state.data_dir,
                    &format!("启动迁移: 已将 {plain} 个豆包账号的明文凭证加密写入 vault"),
                ),
                Err(e) => fs_utils::app_log(
                    &state.data_dir,
                    &format!("启动迁移: 豆包凭证入 vault 失败（数据库未改动，明文保留待重试）: {e}"),
                ),
            }
        }
    }
    // ④ 豆包代理抓包凭证（审查 P2：kv `doubao_captured_credentials` 为明文 JSON
    //    快照，含 session_id/sid_guard/ttwid 会话凭证，违反「凭证只进 vault」红线
    //    → 迁入 vault ns `doubao_captured` 后清空该 kv）。幂等：kv 缺失/空直接跳过；
    //    vault 写成功后才删 kv（失败保留，下次启动重试）；读取侧统一走
    //    [doubao_captured_get]（vault 优先 → 旧 kv 回退一次，兼容未重启场景）。
    {
        const KV_KEY: &str = "doubao_captured_credentials";
        let v: serde_json::Value = crate::store::db(&state.data_dir).kv_get(KV_KEY);
        if v.is_null() {
            // 无该行（首次升级/已迁移）：幂等退出
        } else if v.get("session_id").and_then(|s| s.as_str()).map_or(false, |s| !s.is_empty()) {
            match ns_set(&state.data_dir, "doubao_captured", "credentials", &v) {
                Ok(()) => match crate::store::db(&state.data_dir).kv_delete(KV_KEY) {
                    Ok(()) => fs_utils::app_log(
                        &state.data_dir,
                        "启动迁移: 豆包抓包凭证快照已收敛进 vault 并清空明文 kv",
                    ),
                    Err(e) => fs_utils::app_log(
                        &state.data_dir,
                        &format!(
                            "启动迁移: 清空豆包抓包凭证明文 kv 失败（vault 已有加密副本，下次启动重试）: {e}"
                        ),
                    ),
                },
                Err(e) => fs_utils::app_log(
                    &state.data_dir,
                    &format!("启动迁移: 豆包抓包凭证入 vault 失败（保留明文 kv 下次重试，禁止丢凭证）: {e}"),
                ),
            }
        } else {
            // 残留行但无凭证内容（空对象/损坏数据）：直接清理，避免永远空转
            let _ = crate::store::db(&state.data_dir).kv_delete(KV_KEY);
        }
    }
}

/// 清理目录下残留的临时凭据文件（按前缀匹配，覆盖 write_json 的 .tmp 半成品），返回数量
fn cleanup_temp_in(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0usize;
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with(TEMP_ACCOUNTS_PREFIX) {
            if std::fs::remove_file(entry.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// 启动时清理残留的临时凭据文件（进程崩溃/被杀时未及删除的明文文件）
pub fn cleanup_temp_accounts(state: &AppState) {
    let n = cleanup_temp_in(&state.data_dir);
    if n > 0 {
        fs_utils::app_log(
            &state.data_dir,
            &format!("vault: 已清理 {n} 个残留临时凭据文件"),
        );
    }
}

// ---------------- 单元测试 ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RawAccount;

    #[test]
    fn merge_entry_覆盖非空字段并保留旧值() {
        let old = SecretEntry {
            jwt: "old-jwt".into(),
            refresh_token: "old-rt".into(),
        };
        // 新 jwt 非空、rt 为空 → 只覆盖 jwt
        let merged = merge_entry(Some(old.clone()), "new-jwt", "");
        assert_eq!(merged.jwt, "new-jwt");
        assert_eq!(merged.refresh_token, "old-rt");
        // 全空 → 不变
        let merged = merge_entry(Some(old), "", "");
        assert_eq!(merged.jwt, "old-jwt");
        assert_eq!(merged.refresh_token, "old-rt");
        // 无旧值 → 取新值
        let merged = merge_entry(None, "j", "r");
        assert_eq!(
            merged,
            SecretEntry {
                jwt: "j".into(),
                refresh_token: "r".into()
            }
        );
    }

    #[test]
    fn wipe_placeholders_仅清空凭据保留元数据() {
        let mut file = AccountsFile {
            accounts: vec![
                RawAccount {
                    name: "A".into(),
                    user_id: Some("10001".into()),
                    jwt: "secret-jwt".into(),
                    refresh_token: Some("secret-rt".into()),
                    added_at: Some("t".into()),
                    updated_at: Some("t".into()),
                    dc_id: None,
                    refresh_token_expires_at: None,
                    refresh_token_fails: 0,
                    refresh_token_invalid: false,
                    auth_saved_at: None,
                },
                // 无 uid 的账号不占位（vault 无法按 uid 键存储）
                RawAccount {
                    name: "B".into(),
                    user_id: None,
                    jwt: "keep-jwt".into(),
                    refresh_token: None,
                    added_at: None,
                    updated_at: None,
                    dc_id: None,
                    refresh_token_expires_at: None,
                    refresh_token_fails: 0,
                    refresh_token_invalid: false,
                    auth_saved_at: None,
                },
            ],
        };
        wipe_placeholders(&mut file);
        assert_eq!(file.accounts[0].jwt, "");
        assert_eq!(file.accounts[0].refresh_token, None);
        assert_eq!(file.accounts[0].name, "A");
        assert_eq!(file.accounts[0].user_id, Some("10001".into()));
        assert_eq!(file.accounts[0].added_at, Some("t".into()));
        // 无 uid 账号保持原样
        assert_eq!(file.accounts[1].jwt, "keep-jwt");
    }

    #[test]
    fn cleanup_temp_in_仅删前缀文件() {
        let dir = std::env::temp_dir().join(format!("vault_cleanup_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("trae_checkin_accounts_1.json"), "{}").unwrap();
        std::fs::write(dir.join("trae_checkin_accounts_2.tmp"), "{}").unwrap();
        std::fs::write(dir.join("other.json"), "{}").unwrap();
        std::fs::create_dir(dir.join("trae_checkin_accounts_dir")).unwrap();
        let n = cleanup_temp_in(&dir);
        assert_eq!(n, 2);
        assert!(dir.join("other.json").exists());
        assert!(dir.join("trae_checkin_accounts_dir").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_加解密往返() {
        let plain = b"trae-vault-test-1234567890abcdef";
        let blob = dpapi::protect(plain).expect("protect");
        assert_ne!(blob, plain.to_vec());
        let round = dpapi::unprotect(&blob).expect("unprotect");
        assert_eq!(round, plain.to_vec());
    }

    #[test]
    fn parse_v2_hex文本解析与hex往返() {
        let key = [0xABu8; 32];
        // 标准格式：V2: + 64 位小写 hex（与服务端 docker_main 写出格式一致）
        let text = format!("V2:{}", bytes_to_hex(&key));
        assert_eq!(parse_v2_hex_text(&text).expect("parse V2"), Some(key.to_vec()));
        // 带首尾空白（复制粘贴常见）也能解析
        let text = format!("  V2:{}\r\n", bytes_to_hex(&key));
        assert_eq!(
            parse_v2_hex_text(&text).expect("parse trimmed"),
            Some(key.to_vec())
        );
        // 非 V2: 前缀 → Ok(None)（交由调用方平台原生格式回退）
        assert_eq!(parse_v2_hex_text("deadbeef").unwrap(), None);
        assert_eq!(parse_v2_hex_text("").unwrap(), None);
    }

    #[test]
    fn parse_v2_hex长度或字符非法时报错() {
        // 长度不对（63 位 hex）
        let short = format!("V2:{}a", "ab".repeat(31));
        let err = parse_v2_hex_text(&short).unwrap_err();
        assert!(err.contains("64 位 hex"), "实际报错: {err}");
        // 非 hex 字符（ASCII）→ 被 hexdigit 全量校验拦下
        let bad = format!("V2:{}", "z".repeat(64));
        let err = parse_v2_hex_text(&bad).unwrap_err();
        assert!(err.contains("非 hex 字符"), "实际报错: {err}");
        // 多字节 UTF-8 且总字节长恰为 64（共享目录手工编辑污染场景）：
        // é 从奇数字节偏移 61 开始，旧代码按字节切片会在 char boundary
        // 中间 panic；须收敛为友好 Err（panic 回归用例）
        let multibyte = format!("V2:{}éa", "a".repeat(61));
        assert_eq!(multibyte.len(), 67); // 3 前缀 + 61 + 2 + 1 = 67 字节
        let err = parse_v2_hex_text(&multibyte).unwrap_err();
        assert!(err.contains("非 hex 字符"), "实际报错: {err}");
    }

    #[cfg(windows)]
    #[test]
    fn parse_key_file_dpapi回退与非双格式报错() {
        let dir = std::env::temp_dir().join(format!("vault_parse_dpapi_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vault_key.bin");
        // DPAPI blob（无 V2: 前缀）→ 走回退分支解出原密钥
        let key = [0x5Au8; 32];
        std::fs::write(&path, dpapi::protect(&key).unwrap()).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(parse_key_file(&raw, &path).expect("dpapi fallback"), key.to_vec());
        // 既非 V2: 也非 DPAPI（随机字节）→ 明确报错且点出两种格式
        let err = parse_key_file(&[0xFF, 0x00, 0x13, 0x37], &path).unwrap_err();
        assert!(err.contains("既非 V2:") && err.contains("DPAPI"), "实际报错: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn stronghold_快照往返() {
        // 验证插件 Rust API 用法：创建 client → store 写入 → save → 重新加载读取
        let dir = std::env::temp_dir().join(format!("vault_rs_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roundtrip.stronghold");
        // KeyProvider 要求主密码恰好 32 字节（NC_DATA_SIZE），与生产 generate_password 输出一致
        let password = vec![7u8; 32];
        {
            let sh = Stronghold::new(&path, password.clone()).expect("open new");
            if sh.get_client(CLIENT_PATH.to_vec()).is_err() {
                sh.create_client(CLIENT_PATH.to_vec()).expect("create client");
            }
            let entry = SecretEntry {
                jwt: "jwt-value".into(),
                refresh_token: "rt-value".into(),
            };
            let value = serde_json::to_vec(&entry).unwrap();
            let client = sh.get_client(CLIENT_PATH.to_vec()).unwrap();
            client
                .store()
                .insert("10001".as_bytes().to_vec(), value, None)
                .expect("insert");
            sh.save().expect("save");
        }
        {
            let sh = Stronghold::new(&path, password).expect("reopen");
            // 快照数据不会自动进入 clients map，必须显式 load_client
            sh.load_client(CLIENT_PATH.to_vec()).expect("load client");
            let client = sh.get_client(CLIENT_PATH.to_vec()).unwrap();
            let v = client.store().get("10001".as_bytes()).expect("get");
            let entry: SecretEntry = serde_json::from_slice(&v.expect("record exists")).unwrap();
            assert_eq!(entry.jwt, "jwt-value");
            assert_eq!(entry.refresh_token, "rt-value");
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// 密钥文件原子写入（审查修复 中-1）：首写/覆写内容正确、无临时文件残留、
    /// unix 下保持 0600 权限不变量（mac key file 主源安全要求）
    #[test]
    fn write_key_file_atomic_首写覆写与无临时残留() {
        let dir = std::env::temp_dir().join(format!("vault_atomic_write_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("vault_key.bin");
        // 首写
        write_key_file_atomic(&key_path, "V2:aaaa").expect("首次原子写");
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "V2:aaaa");
        // 覆写已有内容（rename 替换路径）
        write_key_file_atomic(&key_path, "V2:bbbb").expect("覆写原子写");
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "V2:bbbb");
        // 无临时文件残留
        assert!(
            !key_path.with_extension("bin.v2tmp").exists(),
            "临时密钥文件不应残留"
        );
        // unix：rename 后权限随临时文件，应为 0600
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "原子写后 key file 应保持 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 迁移核心（审查修复 中-2 参数注入）：原生格式（纯 hex）→ V2: 文本，
    /// 密钥值回读一致；已是 V2: 时幂等跳过（内容不变）
    #[test]
    fn convert_to_v2_impl_原生格式迁移_已是v2跳过() {
        let dir = std::env::temp_dir().join(format!("vault_convert_v2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("vault_key.bin");
        let key = [0x11u8; 32];
        // 原生纯 hex → 迁移为 V2: 文本
        let native = bytes_to_hex(&key);
        std::fs::write(&key_path, &native).unwrap();
        convert_to_v2_impl(&key_path, native.as_bytes(), &key, &dir);
        let migrated = std::fs::read_to_string(&key_path).unwrap();
        assert!(
            migrated.trim().starts_with("V2:"),
            "迁移后应为 V2: 文本: {migrated}"
        );
        assert_eq!(
            parse_v2_hex_text(&migrated).expect("迁移产物可解析"),
            Some(key.to_vec()),
            "迁移后密钥值不变"
        );
        // 已是 V2: → 幂等跳过，内容不变
        convert_to_v2_impl(&key_path, migrated.as_bytes(), &key, &dir);
        assert_eq!(
            std::fs::read_to_string(&key_path).unwrap().trim(),
            migrated.trim(),
            "已是 V2: 格式时应跳过迁移"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空快照（0 字节）视为不存在（审查修复 低-5）：按「首次创建」处理可正常
    /// 写入且落盘非空——首启 Stronghold::new 建文件后崩溃的残留不再永久拒开
    #[test]
    fn with_open_空快照视为不存在_正常首建() {
        let dir = std::env::temp_dir().join(format!("vault_empty_snap_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("conf")).unwrap();
        let snapshot = dir.join("conf").join("vault.stronghold");
        // 0 字节空快照残留
        std::fs::write(&snapshot, b"").unwrap();
        // key file 以 V2: 共享格式提供主密码（两平台均可解析，不触碰 Keychain）
        let pwd = [0x21u8; 32];
        std::fs::write(
            dir.join("conf").join("vault_key.bin"),
            format!("V2:{}", bytes_to_hex(&pwd)),
        )
        .unwrap();
        // 空快照按「首次创建」处理 → 写入成功
        ns_set(&dir, "test", "k1", &serde_json::json!({"jwt": "j1"}))
            .expect("空快照应按首次创建处理");
        assert!(snapshot_has_data(&snapshot), "写入后快照应非空");
        // 回读一致
        assert_eq!(ns_get(&dir, "test", "k1"), Some(serde_json::json!({"jwt": "j1"})));
        VAULTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 密钥与快照错配防护（审查修复 低-6）：快照存在但密钥被替换 → 拒绝打开
    /// （Err），且空 client 不得经 save() 覆盖原快照（快照字节不变）。
    /// Windows 路径：纯 hex 非 DPAPI blob → 读密钥失败 Err；macOS 路径：解析出
    /// pwd2 后 Stronghold/load_client 对 pwd1 快照失败 → 错配防护 Err。
    /// 两平台均 Err，断言不区分错误来源。
    #[test]
    fn with_open_密钥与快照错配_拒绝打开且快照不被覆盖() {
        let dir = std::env::temp_dir().join(format!("vault_mismatch_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("conf")).unwrap();
        let snapshot = dir.join("conf").join("vault.stronghold");
        // 1) 用 pwd1 首建快照（V2: 共享格式主密码，两平台均可解析）
        let pwd1 = [0x33u8; 32];
        std::fs::write(
            dir.join("conf").join("vault_key.bin"),
            format!("V2:{}", bytes_to_hex(&pwd1)),
        )
        .unwrap();
        ns_set(&dir, "test", "k1", &serde_json::json!({"jwt": "j1"}))
            .expect("首建快照应成功");
        assert!(snapshot_has_data(&snapshot));
        let before = std::fs::read(&snapshot).unwrap();
        // 2) 篡改 key file 为另一密钥的纯 hex，并强制下次重开（缓存里还是 pwd1 句柄）
        let pwd2 = [0xEEu8; 32];
        std::fs::write(dir.join("conf").join("vault_key.bin"), bytes_to_hex(&pwd2)).unwrap();
        VAULTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&dir);
        // 3) 错配 → Err，且快照字节不变（防空 client 覆盖）
        let r = ns_set(&dir, "test", "k1", &serde_json::json!({"jwt": "j2"}));
        assert!(r.is_err(), "密钥与快照错配时必须拒绝打开");
        assert_eq!(std::fs::read(&snapshot).unwrap(), before, "快照不得被空 client 覆盖");
        VAULTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
