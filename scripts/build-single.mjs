import fs from "node:fs";
import path from "node:path";
import * as esbuild from "esbuild";

const root = process.cwd();
const outDir = path.join(root, "dist");
fs.mkdirSync(outDir, { recursive: true });

const result = await esbuild.build({
  entryPoints: [path.join(root, "src", "main.tsx")],
  bundle: true,
  minify: true,
  format: "iife",
  loader: { ".png": "dataurl" },
  outfile: path.join(outDir, "app.js"),
  write: false,
  logLevel: "silent",
});

let jsCode = "";
let cssCode = "";
for (const file of result.outputFiles) {
  if (file.path.endsWith(".js")) {
    jsCode = file.text.replace(/<\/script/gi, "<\\/script");
  } else if (file.path.endsWith(".css")) {
    cssCode = file.text.replace(/<\/style/gi, "<\\/style");
  }
}

const iconPath = path.join(root, "src", "probedock-icon.png");
const iconLink = fs.existsSync(iconPath)
  ? `<link rel="icon" type="image/png" href="data:image/png;base64,${fs.readFileSync(iconPath).toString("base64")}">`
  : "";

const themeInit = `<meta name="color-scheme" content="light dark"><script>try{var m=localStorage.getItem("tracebench.colorScheme");document.querySelector('meta[name="color-scheme"]').content=m==="light"||m==="dark"||m==="light dark"?m:"dark"}catch(e){}</script>`;

const singleHtml = `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">${themeInit}${iconLink}<title>ProbeDock · 嵌入式 AI 调试坞</title><style>${cssCode}</style></head><body><div id="root"></div><script>${jsCode}</script></body></html>`;

for (const htmlName of ["ProbeDock.html", "Tracebench.html"]) {
  fs.writeFileSync(path.join(outDir, htmlName), singleHtml, "utf8");
}
const deliveryDir = path.join(root, "target", "delivery");
if (fs.existsSync(deliveryDir)) {
  for (const htmlName of ["ProbeDock.html", "Tracebench.html"]) {
    fs.writeFileSync(path.join(deliveryDir, htmlName), singleHtml, "utf8");
  }
}
console.log(`Built dist/ProbeDock.html (${singleHtml.length} bytes)`);
