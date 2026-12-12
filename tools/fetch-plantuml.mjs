#!/usr/bin/env node
/**
 * 取 PlantUML 资产：把 npm 包 @plantuml/core 的**浏览器构建**解出到 `tools/plantuml/`。
 *
 *   node tools/fetch-plantuml.mjs                 自动获取（已就位且与 pin 一致 → 直接跳过）
 *   node tools/fetch-plantuml.mjs --verify        只校验（不联网）
 *   node tools/fetch-plantuml.mjs --force         忽略已就位的那份，重新获取
 *   node tools/fetch-plantuml.mjs --from <tgz>    完全离线：用本地 tarball（气隙机器 / CI 缓存）
 *   node tools/fetch-plantuml.mjs --hash <tgz>    打印某个 tarball 的 sha256（登记新版本时用）
 *
 * 版本由 `tools/plantuml.version`（**入库**）钉住，与 `tools/d2.version` 同一口径。
 * 获取顺序 / sha256 防线 / Windows npm.cmd 引号处理全部与 fetch-d2.mjs 相同（那边注释是权威解释）。
 *
 * ## 版本下限：1.2026.6（许可红线）
 *
 * @plantuml/core 自 **1.2026.6** 起才是 MIT；更早的版本是 GPL-3.0-or-later，
 * 与本仓库 Apache-2.0 的分发方式不兼容。所以 pin 低于 1.2026.6 直接拒绝，
 * 且解出的 LICENSE 必须含 MIT 声明（`problems()` 每次都核对）。
 *
 * ## 产物（都落在 `tools/plantuml/`，.gitignore 已忽略）
 *
 *   plantuml.js     PlantUML 本体（TeaVM → 纯 JS，约 3.2MB；ESM，导出 render / renderToString）
 *   viz-global.js   Graphviz 14.x 的 WASM 布局引擎（约 1.4MB，wasm 以内联 base64 在里面；
 *                   **经典脚本**，必须先于 plantuml.js 加载，UMD 会把 Viz 挂到全局）
 *   LICENSE         上游 MIT 正文（随包分发时的归属声明，正式文本另见仓库根 NOTICE）
 *   .manifest.json  版本 + 每个文件的字节数与 sha256（`--verify` 与幂等跳过的判据）
 *
 * 刻意不取的成员：emoji.js（1.8MB 表情）、openiconic.js（图标）、themes.js、
 * plantuml-wasm.js / plantuml.wasm（实验性 Wasm GC 构建，需 Chrome 119+，第一版不用）、
 * demo HTML/CSS。要支持 `<:emoji:>` / 图标语法时再按需登记进 MEMBERS。
 *
 * ## 为什么不能放进 `ui/`
 *
 * 与 D2 同一条红线：`build.frontendDist = "../ui"` 会把 ui 再嵌进 exe 一份。
 * 运行时资产按挂载点约定落在 `tools/<挂载点>/`，随包形态进 `assets/`
 * （挂载点注册在 crates/assets —— spike 阶段尚未注册，先由 spike 探针按同一目录布局供文件）。
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const PUML_DIR = join(ROOT, "tools", "plantuml");
const PIN_FILE = join(ROOT, "tools", "plantuml.version");
const ENGINE = join(PUML_DIR, "plantuml.js");
const VIZ = join(PUML_DIR, "viz-global.js");
const LICENSE = join(PUML_DIR, "LICENSE");
const MANIFEST = join(PUML_DIR, ".manifest.json");

const PACKAGE = "@plantuml/core";
const LICENSE_MARKER = "under the terms of the MIT License";
/** MIT 起始版本（含）。低于它的 pin 直接拒绝 —— GPL 版本不能进安装包。 */
const MIN_VERSION = [1, 2026, 6];

/** 版本 → **tarball** 的 sha256。镜像换内容也拦得住（只钉版本号拦不住）。
 *
 *  登记新版本：先把包取到本地（`npm pack @plantuml/core@<版本>`），
 *  跑 `node tools/fetch-plantuml.mjs --hash <tgz>` 得到 sha256，抄进这张表，再改 `tools/plantuml.version`。 */
const TARBALL_SHA = {
  "1.2026.10": "00e3d2849d443dd77d6ca9bdf8aedc63bd26ff86025972b617cb96f4678655ca",
};

/** tarball 里我们要的三个成员（取舍理由见文件头）。 */
const MEMBERS = ["package/plantuml.js", "package/viz-global.js", "package/LICENSE"];
/** 镜像候选：`null` = npm 的默认 registry（走机器上的 npm 配置，含代理）。 */
const REGISTRIES = [null, "https://registry.npmmirror.com"];
const DEFAULT_REGISTRY = "https://registry.npmjs.org";

const argv = process.argv.slice(2);
const VERIFY_ONLY = argv.includes("--verify");
const FORCE = argv.includes("--force");
const fromArg = argv.indexOf("--from");
const FROM = fromArg >= 0 ? resolve(argv[fromArg + 1] || "") : null;
const hashArg = argv.indexOf("--hash");
const HASH_ONLY = hashArg >= 0 ? resolve(argv[hashArg + 1] || "") : null;
const versionArg = argv.find((a) => a.startsWith("--version="));
const VERSION_OVERRIDE = versionArg ? versionArg.slice("--version=".length) : null;

const TTY = process.stdout.isTTY;
const log = (s = "") => process.stdout.write(`${s}\n`);
const red = (s) => (TTY ? `\x1b[31m${s}\x1b[0m` : s);
const green = (s) => (TTY ? `\x1b[32m${s}\x1b[0m` : s);
const yellow = (s) => (TTY ? `\x1b[33m${s}\x1b[0m` : s);
const dim = (s) => (TTY ? `\x1b[2m${s}\x1b[0m` : s);
const mb = (n) => (n / 1024 / 1024).toFixed(1) + "MB";

const sha256 = (file) => createHash("sha256").update(readFileSync(file)).digest("hex");

/** 版本 pin（入库的那份）；缺了、格式不对、或低于 MIT 起始版本就直接报错。 */
function readPin() {
  if (!existsSync(PIN_FILE)) {
    log(red(`✗ 缺版本 pin 文件 ${PIN_FILE}`));
    process.exit(2);
  }
  const v = readFileSync(PIN_FILE, "utf8").trim();
  if (!/^\d+\.\d+\.\d+$/.test(v)) {
    log(red(`✗ ${PIN_FILE} 内容不是合法的语义化版本号：'${v}'`));
    process.exit(2);
  }
  const picked = VERSION_OVERRIDE || v;
  const parts = picked.split(".").map(Number);
  for (let i = 0; i < 3; i++) {
    if (parts[i] > MIN_VERSION[i]) break;
    if (parts[i] < MIN_VERSION[i]) {
      log(red(`✗ ${PACKAGE}@${picked} 低于 MIT 起始版本 ${MIN_VERSION.join(".")}（更早版本是 GPL-3.0，不能随包分发）`));
      process.exit(2);
    }
  }
  return picked;
}

function readManifest() {
  if (!existsSync(MANIFEST)) return null;
  try {
    return JSON.parse(readFileSync(MANIFEST, "utf8"));
  } catch (e) {
    return null;
  }
}

/** 一份就位的产物是否完整且与 pin 一致。返回 null 表示通过，否则是原因。 */
function problems(version) {
  const m = readManifest();
  if (!m) return `缺清单 ${MANIFEST}`;
  if (m.version !== version) return `清单版本(${m.version})与 pin(${version})不一致`;
  for (const [path, file] of [
    ["plantuml.js", ENGINE],
    ["viz-global.js", VIZ],
    ["LICENSE", LICENSE],
  ]) {
    const want = (m.files || []).find((f) => f.path === path);
    if (!want) return `清单缺少 ${path} 条目`;
    if (!existsSync(file)) return `缺少 ${file}`;
    const bytes = statSync(file).size;
    if (bytes !== want.bytes) return `${path} 字节数不符：实际 ${bytes}，清单 ${want.bytes}`;
    const got = sha256(file);
    if (got !== want.sha256) return `${path} sha256 不符：实际 ${got}，清单 ${want.sha256}`;
  }
  // 归属：随包分发的东西必须有可核对的许可证正文（与 fetch-d2.mjs 同一理由）
  if (!readFileSync(LICENSE, "utf8").includes(LICENSE_MARKER)) {
    return `LICENSE 不是 MIT 正文（@plantuml/core 自 1.2026.6 起声明为 MIT）`;
  }
  return null;
}

/* ---------------------------------------------------------------- 取 tarball */

function npmCandidates() {
  const out = [];
  const bundled = join(ROOT, "tools", "node", process.platform === "win32" ? "npm.cmd" : "npm");
  if (existsSync(bundled)) out.push(bundled);
  out.push(process.platform === "win32" ? "npm.cmd" : "npm");
  return out;
}

/** 跑一次 npm（Windows .cmd 的引号处理与 fetch-d2.mjs 相同，那边注释是权威解释）。 */
function runNpm(cmd, args, cwd) {
  const quote = (a) => (/[\s"^&|<>]/.test(a) ? `"${String(a).replace(/"/g, '""')}"` : a);
  if (process.platform === "win32" && /\.(cmd|bat)$/i.test(cmd)) {
    const com = process.env.ComSpec || "cmd.exe";
    return spawnSync(com, ["/d", "/s", "/c", quote(cmd), ...args.map(quote)], { encoding: "utf8", cwd });
  }
  return spawnSync(cmd, args, { encoding: "utf8", cwd });
}

/** `npm pack` 取包（写到 `dest`，故用 cwd 而不是 `--pack-destination`，少一个可能带空格的参数）。 */
function packViaNpm(version, dest, registry) {
  const spec = `${PACKAGE}@${version}`;
  for (const cmd of npmCandidates()) {
    const args = ["pack", spec];
    if (registry) args.push(`--registry=${registry}`);
    const r = runNpm(cmd, args, dest);
    const label = `${cmd} (${registry || "默认 registry"})`;
    if (r.error) {
      log(dim(`  ${label} 不可用：${r.error.message}`));
      continue;
    }
    const tgz = (readdirSync(dest) || []).find((f) => f.endsWith(".tgz"));
    if (r.status === 0 && tgz) {
      log(dim(`  npm pack 成功（${label}）`));
      return join(dest, tgz);
    }
    log(dim(`  ${label} 失败（exit=${r.status}）`));
    const tail = String(r.stderr || r.stdout || "").trim().split("\n").slice(-3).join("\n    ");
    if (tail) log(dim(`    ${tail}`));
  }
  return null;
}

/** 机器上没有 npm 时的兜底：直接从 registry 下 tarball（URL 形态见 npm registry 约定）。 */
async function downloadDirect(version, dest, registry) {
  const base = registry || DEFAULT_REGISTRY;
  const url = `${base}/${PACKAGE}/-/core-${version}.tgz`;
  try {
    const r = await fetch(url, { redirect: "follow" });
    if (!r.ok) {
      log(dim(`  HTTP ${r.status} —— ${url}`));
      return null;
    }
    const buf = Buffer.from(await r.arrayBuffer());
    const file = join(dest, `plantuml-core-${version}.tgz`);
    writeFileSync(file, buf);
    log(dim(`  直接下载成功（${base}，${mb(buf.length)}）`));
    return file;
  } catch (e) {
    log(dim(`  直接下载失败：${(e && e.message) || e} —— ${url}`));
    return null;
  }
}

/** 按顺序试四条路，返回第一个可用的 tarball 路径。 */
async function acquire(version, dest) {
  if (FROM) {
    if (!existsSync(FROM)) {
      log(red(`✗ --from 指定的文件不存在：${FROM}`));
      process.exit(2);
    }
    log(`使用 --from 指定的 tarball：${FROM}`);
    return FROM;
  }

  const cached = join(PUML_DIR, `plantuml-core-${version}.tgz`);
  if (existsSync(cached)) {
    log(`使用已缓存的 tarball：${cached}`);
    return cached;
  }

  log(`获取 ${PACKAGE}@${version} …`);
  for (const registry of REGISTRIES) {
    const packed = packViaNpm(version, dest, registry);
    if (packed) return packed;
  }
  for (const registry of REGISTRIES) {
    const got = await downloadDirect(version, dest, registry);
    if (got) return got;
  }
  return null;
}

/* ---------------------------------------------------------------- 校验 tarball */

/** tarball 的 sha256 必须与 `TARBALL_SHA` 里登记的一致（没登记的版本直接失败，理由见 fetch-d2.mjs）。 */
function checkTarball(tgz, version) {
  const want = TARBALL_SHA[version];
  const got = sha256(tgz);
  if (!want) {
    log(red(`✗ ${PACKAGE}@${version} 的 tarball sha256 还没登记`));
    log("");
    log(`  实测：${got}`);
    log(`  请把它抄进 tools/fetch-plantuml.mjs 的 TARBALL_SHA（然后重跑），键是 "${version}"。`);
    log(dim("  换版本时这是**故意**的手工一步：哈希是这条路唯一的防线。"));
    process.exit(1);
  }
  if (got !== want) {
    log(red(`✗ tarball sha256 不符（可能是镜像投毒或下载损坏）`));
    log(`  实际：${got}`);
    log(`  期望：${want}`);
    process.exit(1);
  }
  log(green(`✓ tarball 校验通过（${mb(statSync(tgz).size)}，sha256 ${got.slice(0, 12)}…）`));
}

/* ---------------------------------------------------------------- 解包与落盘 */

function extract(tgz, dest) {
  const r = spawnSync("tar", ["-xzf", tgz, "-C", dest, ...MEMBERS], { encoding: "utf8" });
  if (r.error) {
    log(red(`✗ 调用 tar 失败：${r.error.message}（需要 bsdtar：Windows 10+ / macOS / Linux 自带）`));
    process.exit(2);
  }
  if (r.status !== 0) {
    log(red(`✗ 解包失败（exit=${r.status}）`));
    if (r.stderr) log(dim(r.stderr.trim()));
    process.exit(2);
  }
  for (const m of MEMBERS) {
    if (!existsSync(join(dest, m))) {
      log(red(`✗ tarball 里没有 ${m}`));
      process.exit(2);
    }
  }
}

function install(tmp, version) {
  mkdirSync(PUML_DIR, { recursive: true });
  const picks = [
    ["package/plantuml.js", ENGINE],
    ["package/viz-global.js", VIZ],
    ["package/LICENSE", LICENSE],
  ];
  const files = [];
  for (const [from, to] of picks) {
    // 临时目录常在别的盘（Windows 下 C: vs 项目盘），所以"移动"用复制
    rmSync(to, { force: true });
    copyFileSync(join(tmp, from), to);
    files.push({ path: to.slice(PUML_DIR.length + 1), bytes: statSync(to).size, sha256: sha256(to) });
  }
  writeFileSync(MANIFEST, JSON.stringify({ version, files }, null, 2) + "\n", "utf8");
  return files;
}

/* ---------------------------------------------------------------- 主流程 */

async function main() {
  if (HASH_ONLY) {
    if (!existsSync(HASH_ONLY)) {
      log(red(`✗ 文件不存在：${HASH_ONLY}`));
      return 2;
    }
    log(sha256(HASH_ONLY));
    return 0;
  }

  const version = readPin();

  if (VERIFY_ONLY) {
    const bad = problems(version);
    if (bad) {
      log(red(`✗ 校验失败：${bad}`));
      log(yellow("  先跑一次 node tools/fetch-plantuml.mjs 获取（或 --from <tgz> 走离线包）"));
      return 1;
    }
    log(green(`✓ tools/plantuml/ 校验通过（plantuml.js ${mb(statSync(ENGINE).size)} + viz-global.js ${mb(statSync(VIZ).size)}）`));
    log(dim(`  版本 ${PACKAGE}@${version} · 归属 ${LICENSE.slice(ROOT.length + 1)} · 清单 ${MANIFEST.slice(ROOT.length + 1)}`));
    return 0;
  }

  // 幂等：与 pin 完全一致就不动它（与 fetch-d2.mjs 同一行为）
  if (!FORCE && !FROM) {
    const bad = problems(version);
    if (!bad) {
      log(green(`✓ PlantUML 资产已就位且与 pin 一致（${PACKAGE}@${version}），跳过获取`));
      log(dim(`  产物 ${ENGINE.slice(ROOT.length + 1)}（${mb(statSync(ENGINE).size)}）—— 要重取加 --force`));
      return 0;
    }
    log(yellow(`需要重新获取：${bad}`));
  }

  const tmp = mkdtempSync(join(tmpdir(), "diagramon-plantuml-"));
  try {
    const tgz = await acquire(version, tmp);
    if (!tgz) {
      log(red(`✗ 取不到 ${PACKAGE}@${version} 的 tarball`));
      log("");
      log("  四条路都试过了：--from / 本地缓存 / npm pack（默认 registry 与 npmmirror）/ 直接下载。");
      log("  有网机器上也可以手工取一次再拷过来：");
      log(`    npm pack ${PACKAGE}@${version}`);
      log(`    node tools/fetch-plantuml.mjs --from ./plantuml-core-${version}.tgz`);
      return 2;
    }
    checkTarball(tgz, version);
    extract(tgz, tmp);
    const files = install(tmp, version);
    log(green(`✓ 解出 ${ENGINE.slice(ROOT.length + 1)}（${mb(files[0].bytes)}）+ ${VIZ.slice(ROOT.length + 1)}（${mb(files[1].bytes)}），${PACKAGE}@${version}`));
    log(dim(`  归属与清单：${LICENSE.slice(ROOT.length + 1)} / ${MANIFEST.slice(ROOT.length + 1)}`));
    return 0;
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

process.exit(await main());