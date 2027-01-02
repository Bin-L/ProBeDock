// 打开 WebView2 远程调试端口后，检查真实桌面界面：版本、更新检查、后台服务状态。
// 用法：node scripts/desktop-smoke.mjs <版本> <截图目录> [--require-update-check]
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [version, outDir, flag] = process.argv.slice(2);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function until(what, ms, fn) {
  const end = Date.now() + ms;
  let last;
  while (Date.now() < end) {
    try {
      last = await fn();
      if (last) return last;
    } catch (e) {
      last = e;
    }
    await sleep(500);
  }
  throw new Error(`${what}超时：${last}`);
}

const page = await until("连接界面", 30000, async () =>
  (await (await fetch("http://127.0.0.1:9222/json")).json()).find((t) => t.type === "page")
);
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((ok, fail) => {
  ws.onopen = ok;
  ws.onerror = () => fail(new Error("无法连接界面调试端口"));
});
let seq = 0;
const waiting = new Map();
ws.onmessage = (m) => {
  const msg = JSON.parse(m.data);
  waiting.get(msg.id)?.(msg);
  waiting.delete(msg.id);
};
const send = (method, params = {}) =>
  new Promise((ok, fail) => {
    const id = ++seq;
    waiting.set(id, (msg) => (msg.error ? fail(new Error(msg.error.message)) : ok(msg.result)));
    ws.send(JSON.stringify({ id, method, params }));
  });
const evaluate = async (expression) => {
  const r = await send("Runtime.evaluate", { expression, returnByValue: true });
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
  return r.result.value;
};
const shot = async (name) => {
  const { data } = await send("Page.captureScreenshot", { format: "png" });
  writeFileSync(join(outDir, `${name}.png`), Buffer.from(data, "base64"));
};
const status = () => evaluate("document.querySelector('.statusbar')?.innerText");

mkdirSync(outDir, { recursive: true });
try {
  await until("后台服务就绪", 30000, async () => (await status())?.includes("后台服务正常"));
  const label = await until("更新检查", 45000, async () => {
    const text = await evaluate("[...document.querySelectorAll('.statusbar button')].at(-1)?.innerText");
    return text && !text.includes("正在检查") && text;
  });
  console.log(`状态栏：${label}`);
  if (!label.startsWith(`v${version}`)) throw new Error(`版本应为 ${version}，界面显示「${label}」`);
  await shot("main");
  await evaluate("[...document.querySelectorAll('.statusbar button')].at(-1).click()");
  const update = await until("更新页面", 5000, () => evaluate("document.querySelector('#update')?.innerText"));
  console.log(`更新页面：${update.replace(/\s+/g, " ")}`);
  await shot("update");
  // 服务器暂时不可用不应挡住构建，只在要求时判为失败。
  if (label.includes("检查更新失败")) {
    console.log("::warning::真实桌面界面没能检查更新");
    if (flag === "--require-update-check") process.exitCode = 1;
  }
} catch (e) {
  await shot("failed").catch(() => {});
  console.error(e.message);
  process.exitCode = 1;
} finally {
  ws.close();
}
