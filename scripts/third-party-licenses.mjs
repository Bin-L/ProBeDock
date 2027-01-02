// 生成 dist/THIRD-PARTY-LICENSES.txt：随软件分发的第三方组件及其许可证原文。
// 组件取自锁定的依赖，只含实际编进 Windows 程序的部分；缺许可证原文时报错，不漏列。
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const root = path.resolve(import.meta.dirname, "..");
const read = (file) => fs.readFileSync(file, "utf8").replace(/\r\n?/g, "\n").replace(/[ \t]+$/gm, "").trim();
const extra = (name) => read(path.join(root, "scripts/licenses", name));
const apache = read(path.join(root, "LICENSE"));

/** 源码包里没带许可证原文的组件：取上游仓库的文件，或同一项目另一个包里的文件。 */
const borrowed = {
  "webview2-com": () => extra("webview2-rs.txt"),
  "webview2-com-macros": () => extra("webview2-rs.txt"),
  "webview2-com-sys": () => extra("webview2-rs.txt"),
  "alloc-stdlib": (texts) => texts("alloc-no-stdlib"),
  selectors: (texts) => texts("cssparser"),
};

function licenseFiles(dir) {
  return fs
    .readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((f) => f.isFile() && /^(licen[sc]e|copying|notice|unlicense|copyright)/i.test(f.name))
    .map((f) => path.join(f.parentPath, f.name))
    // hidapi 可在 GPL、BSD 和原始许可证中任选，这里不用 GPL。
    .filter((f) => !/gpl|node_modules|\.(rs|json)$/i.test(path.relative(dir, f)))
    .sort();
}

/** 从根包出发，只沿运行时依赖走，不含构建和测试依赖。 */
function crates(manifest) {
  const meta = JSON.parse(
    execFileSync(
      "cargo",
      ["metadata", "--locked", "--format-version", "1", "--filter-platform", "x86_64-pc-windows-msvc", "--manifest-path", path.join(root, manifest)],
      { maxBuffer: 1 << 28, stdio: ["ignore", "pipe", "inherit"] },
    ),
  );
  const packages = new Map(meta.packages.map((p) => [p.id, p]));
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
  const seen = new Set();
  const queue = [meta.resolve.root];
  while (queue.length) {
    const id = queue.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    for (const dep of nodes.get(id).deps) if (dep.dep_kinds.some((k) => k.kind === null)) queue.push(dep.pkg);
  }
  return [...seen].map((id) => packages.get(id)).filter((p) => p.source);
}

const components = new Map();
const add = (name, version, license, url, texts) => components.set(`${name} ${version}`, { name, version, license, url, texts });

const rust = new Map(["capture/Cargo.toml", "src-tauri/Cargo.toml"].flatMap(crates).map((p) => [p.id, p]));
const textsOf = (p) => licenseFiles(path.dirname(p.manifest_path)).map(read);
const byName = (name) => {
  const found = [...rust.values()].find((p) => p.name === name);
  return found ? textsOf(found) : [];
};
for (const p of rust.values()) {
  let texts = textsOf(p);
  if (!texts.length) texts = [borrowed[p.name]?.(byName) ?? []].flat();
  if (!texts.length && /Apache-2\.0/.test(p.license ?? "") && !/ AND /.test(p.license)) texts = [apache];
  if (!texts.length) throw new Error(`${p.name} ${p.version}（${p.license}）没有许可证原文，请补到 scripts/licenses`);
  add(p.name, p.version, p.license ?? "见许可证原文", `https://crates.io/crates/${p.name}/${p.version}`, texts);
}
for (const name of ["react", "react-dom", "scheduler"]) {
  const dir = path.join(root, "node_modules", name);
  const p = JSON.parse(read(path.join(dir, "package.json")));
  add(name, p.version, p.license, `https://www.npmjs.com/package/${name}/v/${p.version}`, licenseFiles(dir).map(read));
}
add("Rust 标准库", "", "MIT OR Apache-2.0", "https://github.com/rust-lang/rust", [apache]);
add("Microsoft Edge WebView2 SDK（WebView2Loader）", "", "BSD-3-Clause", "https://www.nuget.org/packages/Microsoft.Web.WebView2", [extra("webview2-sdk.txt")]);
add("NSIS（安装程序）", "", "Zlib AND bzip2 AND CPL-1.0", "https://nsis.sourceforge.io", [extra("nsis.txt")]);
add("nsis-tauri-utils（安装程序）", "", "MIT OR Apache-2.0", "https://github.com/tauri-apps/nsis-tauri-utils", [extra("nsis-tauri-utils.txt")]);

const list = [...components.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : a.version < b.version ? -1 : 1));
// 只有换行、空格不同的原文算同一份。
const groups = new Map();
for (const c of list) {
  for (const text of c.texts) {
    const key = text.replace(/\s+/g, " ");
    if (!groups.has(key)) groups.set(key, { text, users: new Set() });
    groups.get(key).users.add(`${c.name} ${c.version}`.trim());
  }
}

const line = "=".repeat(78);
const out = `ProbeDock 第三方许可证

ProbeDock 本身以 Apache License 2.0 发布（见 LICENSE），并包含下列 ${list.length} 个第三方组件，
各组件按其自己的许可证授权。许可证写作“A OR B”的，可任选其一。
MPL-2.0 组件未经修改，源代码可从所列网址下载。

${line}
组件
${line}

${list.map((c) => `${`${c.name} ${c.version}`.trim()}\n    ${c.license}\n    ${c.url}`).join("\n")}

${[...groups.values()].map((g) => `${line}\n适用于：${[...g.users].join("、")}\n${line}\n\n${g.text}\n`).join("\n")}`;

const file = path.join(root, "dist/THIRD-PARTY-LICENSES.txt");
fs.mkdirSync(path.dirname(file), { recursive: true });
// 带 BOM 和 CRLF，旧版记事本也能正常显示中文。
fs.writeFileSync(file, `\uFEFF${out}`.replace(/\n/g, "\r\n"), "utf8");
console.log(`已生成 dist/THIRD-PARTY-LICENSES.txt：${list.length} 个组件，${groups.size} 份许可证原文`);
