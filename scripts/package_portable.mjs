#!/usr/bin/env node
/** 把 release 构建产物打包为 portable zip：
 *   AI Work 助手_<version>_x64_portable.zip
 * 内容布局（与 Tauri 安装包一致，exe 直接读取同目录 resources/）：
 *   AI Work 助手/               ← 顶层目录用产品名（APP 显示名称）
 *     ai-work-assistant.exe     ← 主程序名取 tauri.conf.json 的 mainBinaryName
 *     resources/ps/              (来自 src-ps/；python 资源目录已随 Rust 化移除)
 *
 * zip 由纯 Node 实现（node:zlib deflateRaw + 手写 ZIP 结构）生成
 * （deflate 压缩 + UTF-8 文件名标志，正确支持中文顶层目录名），零第三方依赖。
 * 不用 tar.exe：CI runner 上 bsdtar 对含中文目录名的遍历恒崩溃（0xC0000005）。
 */
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';
import { deflateRawSync } from 'node:zlib';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const SRC_TAURI = resolve(ROOT, 'src-tauri');
const CONF = resolve(SRC_TAURI, 'tauri.conf.json');
const OUT_DIR = resolve(ROOT, 'release');

// 主程序候选：优先 mainBinaryName 命名的产物，兼容旧的 cargo 包名产物
const EXE_CANDIDATES = [
  resolve(SRC_TAURI, 'target/release/ai-work-assistant.exe'),
  resolve(SRC_TAURI, 'target/release/trae-work-assistant.exe'),
];

const SKIP_DIRS = new Set(['__pycache__', '.git']);

const die = (msg) => {
  console.error(msg);
  process.exit(1);
};

/** 递归复制目录（跳过 SKIP_DIRS；保留相对结构，对齐原 walk_copy） */
function walkCopy(src, dst) {
  mkdirSync(dst, { recursive: true });
  const walk = (dir, rel) => {
    for (const ent of readdirSync(dir, { withFileTypes: true })) {
      if (ent.isDirectory()) {
        if (SKIP_DIRS.has(ent.name)) continue;
        walk(join(dir, ent.name), join(rel, ent.name));
      } else {
        const t = join(dst, rel, ent.name);
        mkdirSync(dirname(t), { recursive: true });
        copyFileSync(join(dir, ent.name), t);
      }
    }
  };
  walk(src, '');
}

/** 极简 glob（支持段内 `*` 与整段 `**`，语义对齐 Python glob.glob recursive 的实际用法） */
function globList(pattern) {
  const segs = pattern.replace(/\//g, '\\').split('\\');
  // 最深的无通配符前缀作为遍历起点（** 属通配段，不算固定前缀）
  let fixed = 0;
  while (fixed < segs.length && !segs[fixed].includes('*')) fixed++;
  const baseDir = segs.slice(0, fixed).join('\\');
  // 纯字面模式（无通配符）：baseDir 即目标本身（可能是单文件，不能当目录遍历）
  if (fixed === segs.length) {
    return existsSync(baseDir) ? [baseDir] : [];
  }
  // 正则构造：按 * 切段、仅对字面段转义再拼接——此前先整段转义会把 * 变 \*，
  // 二次替换 * 时残留反斜杠，正则恒不匹配（配置 glob 资源时全部被 WARN 吞掉）。
  // ** 整段对齐 Python recursive 语义：匹配零或多层目录，吞掉自身后的分隔符
  //（assets\**\a.txt 同时命中 assets\a.txt 与 assets\sub\a.txt）
  const parts = [];
  for (let i = 0; i < segs.length; i++) {
    const s = segs[i];
    if (s === '**') {
      if (i === segs.length - 1) {
        // 段尾 **（Python recursive `dir/**` 形态）：匹配 baseDir 下全部后代
        //（含多层子目录内文件）。不能复用段中 ** 的组——段中组强制以分隔符
        // 结尾，而 walk 产出的路径永不带尾分隔符；也不能带前导分隔符——
        // 前驱字面段已各自追加 `\\`，重复计一个会整体失配（段尾 ** 零匹配，
        // 资源全部被 WARN 吞掉）。不含 baseDir 本身：调用方按 basename 平铺
        // 进 dest，命中根目录会多套一层目录
        parts.push('[^\\\\]+(?:\\\\[^\\\\]+)*');
      } else {
        // 段中 **：匹配零或多层目录并吞掉自身后的分隔符
        //（assets\**\a.txt 同时命中 assets\a.txt 与 assets\sub\a.txt）
        parts.push('(?:[^\\\\]+(?:\\\\[^\\\\]+)*\\\\)?');
      }
    } else {
      parts.push(
        s
          .split('*')
          .map((lit) => lit.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
          .join('[^\\\\]*'),
      );
      if (i < segs.length - 1) parts.push('\\\\');
    }
  }
  const re = new RegExp('^' + parts.join('') + '$');
  if (!existsSync(baseDir)) return [];
  const out = [];
  const walk = (dir) => {
    for (const ent of readdirSync(dir, { withFileTypes: true })) {
      const p = join(dir, ent.name);
      // 目录命中跳过（审查 Low：段尾 `dir/**` 的正则会命中中间子目录本身——
      // 调用方按 basename 平铺后同一文件既留子目录树副本又有平铺副本，且
      // __pycache__ 之外的中间目录平铺无意义）。目录递归复用下方分支（含
      // SKIP_DIRS 剪枝）；当前 conf bundle.resources 为空，属潜在面防御
      if (!ent.isDirectory() && re.test(p)) out.push(p);
      if (ent.isDirectory() && !SKIP_DIRS.has(ent.name)) walk(p);
    }
  };
  walk(baseDir);
  return out;
}

const conf = JSON.parse(readFileSync(CONF, 'utf8'));
const product = conf.productName;
// 版本单源 = Cargo.toml；tauri.conf.json 里的 version 字段已移除（自动回读 Cargo.toml）
let version = conf.version;
if (!version) {
  const m = readFileSync(resolve(SRC_TAURI, 'Cargo.toml'), 'utf8')
    .match(/^version\s*=\s*"(\d+\.\d+\.\d+)"/m);
  if (!m) die('ERROR: 无法从 Cargo.toml 读取版本号');
  version = m[1];
}
const binaryName = conf.mainBinaryName || 'ai-work-assistant';
// resources 形如 {"../src-ps/": "ps/"}（python 资源已随 Rust 化移除）
const resources = conf.bundle?.resources ?? {};

const releaseExe = EXE_CANDIDATES.find((p) => existsSync(p) && statSync(p).isFile());
if (!releaseExe) die(`ERROR: release exe 不存在，已尝试: ${EXE_CANDIDATES.join(', ')}`);

mkdirSync(OUT_DIR, { recursive: true });
// 产物文件名使用中文产品名（如 AI Work 助手_3.0.0_x64_portable.zip）
const zipPath = join(OUT_DIR, `${product}_${version}_x64_portable.zip`);

const tmpRoot = join(OUT_DIR, '_portable_stage');
rmSync(tmpRoot, { recursive: true, force: true });
const stageApp = join(tmpRoot, product);
mkdirSync(stageApp, { recursive: true });

// 1) 主程序按 mainBinaryName 命名放入产品目录
copyFileSync(releaseExe, join(stageApp, `${binaryName}.exe`));

// 2) 资源按 Tauri 布局放入 resources/：
//    resources key 既可为目录（递归复制），也可为 glob 模式（逐文件平铺复制）
const resDir = join(stageApp, 'resources');
for (const [srcRel, destRaw] of Object.entries(resources)) {
  const srcAbs = resolve(SRC_TAURI, srcRel);
  const dest = destRaw.replace(/^[/\\]+|[/\\]+$/g, '');
  if (existsSync(srcAbs) && statSync(srcAbs).isDirectory()) {
    walkCopy(srcAbs, join(resDir, dest));
    continue;
  }
  const matches = globList(srcAbs);
  if (matches.length === 0) {
    console.error('WARN: 资源目录缺失:', srcAbs);
    continue;
  }
  mkdirSync(join(resDir, dest), { recursive: true });
  for (const m of matches) {
    if (statSync(m).isDirectory()) {
      walkCopy(m, join(resDir, dest, basename(m)));
    } else {
      copyFileSync(m, join(resDir, dest, basename(m)));
    }
  }
}

// 3) 打包为 zip（保留内部目录结构，顶层为产品名文件夹）
// 历史：曾用 Windows tar.exe（bsdtar）-a 生成 zip。CI runner 上该二进制对含中文
// 顶层目录名的遍历恒崩溃（status=3221225477 / 0xC0000005 Access Violation，
// System32 与 Git for Windows 两个 bsdtar 同样崩溃，本机 ACP 936 不复现）。
// 现改为纯 Node 实现 zip（node:zlib deflateRaw + 手写 central directory），
// 零外部依赖、不受平台 ACP 影响，且 UTF-8 文件名走通用标志位 bit 11。
function crc32(buf) {
  let c;
  const table = crc32.table ?? (crc32.table = (() => {
    const t = new Int32Array(256);
    for (let n = 0; n < 256; n++) {
      c = n;
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      t[n] = c;
    }
    return t;
  })());
  let crc = -1;
  for (let i = 0; i < buf.length; i++) crc = (crc >>> 8) ^ table[(crc ^ buf[i]) & 0xff];
  return (crc ^ -1) >>> 0;
}

/** 递归收集待打包文件：[{ name: zip 内相对路径(正斜杠), abs }]。
 * 目录项按名称排序遍历——产物 zip 条目顺序确定，配合固定时间戳实现可复现构建。 */
function collectFiles(dir, rel, out) {
  for (const ent of readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0)) {
    if (SKIP_DIRS.has(ent.name)) continue;
    const abs = join(dir, ent.name);
    const name = rel ? `${rel}/${ent.name}` : ent.name;
    if (ent.isDirectory()) collectFiles(abs, name, out);
    else out.push({ name, abs });
  }
  return out;
}

/**
 * 写出 zip：每个文件 deflateRaw 压缩，条目名与内容均按 UTF-8 编码，
 * 通用标志置 bit 11（0x800）声明 UTF-8 文件名——解压工具据此正确还原中文。
 */
function writeZip(zipPath, files) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;
  // 固定 DOS 时间戳（1980-01-01 00:00），避免产物因构建时刻不同而不稳定
  const dosTime = 0;
  const dosDate = (0 << 9) | (1 << 5) | 1;
  for (const f of files) {
    const raw = readFileSync(f.abs);
    const deflated = deflateRawSync(raw, { level: 9 });
    const crc = crc32(raw);
    const nameBuf = Buffer.from(f.name, 'utf8');

    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0); // local file header
    local.writeUInt16LE(20, 4); // version needed
    local.writeUInt16LE(0x0800, 6); // flags: UTF-8 名
    local.writeUInt16LE(8, 8); // method: deflate
    local.writeUInt16LE(dosTime, 10);
    local.writeUInt16LE(dosDate, 12);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(deflated.length, 18);
    local.writeUInt32LE(raw.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    local.writeUInt16LE(0, 28); // extra len
    localParts.push(local, nameBuf, deflated);

    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0); // central dir header
    central.writeUInt16LE(20, 4); // version made by
    central.writeUInt16LE(20, 6); // version needed
    central.writeUInt16LE(0x0800, 8); // flags
    central.writeUInt16LE(8, 10); // method
    central.writeUInt16LE(dosTime, 12);
    central.writeUInt16LE(dosDate, 14);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(deflated.length, 20);
    central.writeUInt32LE(raw.length, 24);
    central.writeUInt16LE(nameBuf.length, 28);
    central.writeUInt16LE(0, 30); // extra
    central.writeUInt16LE(0, 32); // comment
    central.writeUInt16LE(0, 34); // disk
    central.writeUInt16LE(0, 36); // internal attrs
    central.writeUInt32LE(0, 38); // external attrs
    central.writeUInt32LE(offset, 42); // 本地头偏移
    centralParts.push(central, nameBuf);

    offset += local.length + nameBuf.length + deflated.length;
  }
  const centralBuf = Buffer.concat(centralParts);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0); // end of central dir
  end.writeUInt16LE(0, 4);
  end.writeUInt16LE(0, 6);
  end.writeUInt16LE(files.length, 8);
  end.writeUInt16LE(files.length, 10);
  end.writeUInt32LE(centralBuf.length, 12);
  end.writeUInt32LE(offset, 16);
  end.writeUInt16LE(0, 20);
  writeFileSync(zipPath, Buffer.concat([...localParts, centralBuf, end]));
}

const tmpZip = join(OUT_DIR, '_portable_tmp.zip');
rmSync(tmpZip, { force: true });
console.log('正在打包:', zipPath);
const entries = collectFiles(tmpRoot, '', []);
console.log(`待打包文件数: ${entries.length}`);
writeZip(tmpZip, entries);
rmSync(tmpRoot, { recursive: true, force: true });
renameSync(tmpZip, zipPath);
const size = statSync(zipPath).size;
console.log(`OK: ${zipPath}  (${(size / 1024 / 1024).toFixed(2)} MB)`);
