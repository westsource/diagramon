#!/usr/bin/env python
"""PlantUML 渲染 spike：验证 @plantuml/core 浏览器构建在本机 Chromium 内核里真的能离线渲染。

    python tools/dev/plantuml_spike.py

验五件事（对应接入方案里的风险点）：
1. 冷启动耗时：viz-global.js（Graphviz WASM）加载 + plantuml.js import + 首次渲染；
2. 类图（走 Graphviz 布局）与时序图（不走 Graphviz）都能出正确 SVG；
3. 语法错误的行为：多数错误"成功"返回一张画着错误信息的 SVG（含 `[From textarea (line N)]`），
   少数（EOF 类）走 onError —— 两条路都要拿到，行号要能提取；
4. 并发 renderToString：1.2026.10 的 README 声称内部排队（旧版会挂死），实测验证；
5. 零外部网络：渲染全程只允许命中本机静态服务器（local-first 承诺）。

做法与 canvas_probe 同一套：本机 HTTP 按挂载点目录布局供文件（/plantuml/* → tools/plantuml），
CDP 驱动本机 Chrome/Edge（headless + 反后台节流），页面内跑断言、驱动侧收结论。
退出码：0 = 全部通过；1 = 有断言失败；2 = 环境缺件（资产不在位 / 没有 Chrome / 缺 websocket-client）。

spike 阶段结论落 var/plantuml-spike/report.json（/var/ 已 gitignore），不写 ui/.shots。
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "dev"))
from canvas_probe import Cdp as CDP, find_chrome, free_port, http_get_json  # noqa: E402

PUML_DIR = ROOT / "tools" / "plantuml"
OUT_DIR = ROOT / "var" / "plantuml-spike"
PROBE_TIMEOUT_S = 180

MIME = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".mjs": "text/javascript; charset=utf-8",
    ".wasm": "application/wasm",
    ".json": "application/json; charset=utf-8",
    ".svg": "image/svg+xml",
}


def log(msg: str = "") -> None:
    print(msg, flush=True)


def make_handler():
    class Handler(SimpleHTTPRequestHandler):
        def __init__(self, *a, **kw):
            super().__init__(*a, directory=str(OUT_DIR), **kw)

        def translate_path(self, path):
            # /plantuml/* → tools/plantuml（与 crates/assets 挂载点同一布局）；其余 → spike 目录
            clean = path.split("?", 1)[0].split("#", 1)[0]
            if clean.startswith("/plantuml/"):
                return str(PUML_DIR / clean[len("/plantuml/"):])
            return super().translate_path(path)

        def guess_type(self, path):
            for ext, mime in MIME.items():
                if path.endswith(ext):
                    return mime
            return super().guess_type(path)

        def log_message(self, *a):
            pass

    return Handler


# 页面内断言。进度写 window.__spikeLines（驱动侧超时兜底用），结论写返回值。
PROBE_JS = r"""
(async () => {
  const lines = [];
  const say = (s) => { lines.push(s); window.__spikeLines = lines; };
  const out = { ok: false, lines, timings: {}, tests: {} };
  const t = (name, pass, detail) => {
    out.tests[name] = { pass: !!pass, detail: detail || "" };
    say((pass ? "PASS " : "FAIL ") + name + (detail ? " — " + detail : ""));
  };
  try {
    // ── 冷启动计时：viz 经典脚本 → ESM import → 首次渲染 ──
    let mark = performance.now();
    await new Promise((res, rej) => {
      const s = document.createElement("script");
      s.src = "/plantuml/viz-global.js";
      s.onload = res; s.onerror = () => rej(new Error("viz-global.js 加载失败"));
      document.head.appendChild(s);
    });
    out.timings.vizLoadMs = Math.round(performance.now() - mark);
    say("viz-global.js 加载 " + out.timings.vizLoadMs + "ms");

    mark = performance.now();
    const mod = await import("/plantuml/plantuml.js");
    out.timings.engineImportMs = Math.round(performance.now() - mark);
    say("plantuml.js import " + out.timings.engineImportMs + "ms");
    t("exports", typeof mod.renderToString === "function" && typeof mod.render === "function",
      "renderToString/render 均为函数");

    const render = (src, opts) => new Promise((res) => {
      let settled = false;
      const done = (v) => { if (!settled) { settled = true; res(v); } };
      try {
        mod.renderToString(src.split(/\r\n|\r|\n/),
          (svg) => done({ ok: true, svg }),
          (err) => done({ ok: false, err: String(err) }),
          opts);
      } catch (e) { done({ ok: false, err: "throw: " + e }); }
    });

    // ── 1) 类图（Graphviz WASM 布局）：中文 + 继承 + 组合 ──
    const classSrc = "@startuml\nclass 动物 {\n  +名字: String\n  +发声()\n}\nclass 狗 {\n  +吠叫()\n}\nclass 引擎 {\n  +马力: int\n}\n动物 <|-- 狗\n狗 *-- 引擎\n@enduml";
    mark = performance.now();
    const c = await render(classSrc);
    out.timings.firstRenderMs = Math.round(performance.now() - mark);
    say("首次渲染（类图，含 WASM 初始化）" + out.timings.firstRenderMs + "ms");
    out.classSvg = c.svg || null;
    t("class.render", c.ok && /<svg[\s>]/.test(c.svg || ""), c.ok ? (c.svg || "").length + " bytes SVG" : c.err);
    if (c.ok) {
      const doc = new DOMParser().parseFromString(c.svg, "image/svg+xml");
      const texts = [...doc.querySelectorAll("text")].map((n) => n.textContent);
      t("class.chinese", texts.some((x) => x.includes("动物")) && texts.some((x) => x.includes("引擎")),
        "SVG 文本含中文类名");
      t("class.noErrorImage", !/Syntax Error|cannot be parsed|ErrorText/i.test(c.svg), "不是错误图");
      // 继承空心三角 + 组合实心菱形：polygon 数量 ≥ 2
      t("class.arrows", doc.querySelectorAll("polygon").length >= 2,
        doc.querySelectorAll("polygon").length + " 个 polygon（箭头/菱形）");
    }

    // ── 2) 时序图（不走 Graphviz）──
    mark = performance.now();
    const s = await render("@startuml\n用户 -> 网关: HTTPS 请求\n网关 -> 用户服务: 令牌校验\n用户服务 --> 用户: 200 OK\n@enduml");
    out.timings.sequenceRenderMs = Math.round(performance.now() - mark);
    out.sequenceSvg = s.svg || null;
    t("sequence.render", s.ok && /<svg[\s>]/.test(s.svg || "") && /令牌校验/.test(s.svg || ""),
      s.ok ? out.timings.sequenceRenderMs + "ms" : s.err);

    // ── 3) 语法错误两条路 ──
    const bad = await render("@startuml\ntotallyBogusKeyword Foo Bar\n@enduml");
    out.badSvg = bad.svg || null;
    const m = bad.ok && (bad.svg || "").match(/\[From textarea \(line (\d+)\)/);
    t("error.svgWithLine", bad.ok && !!m && /Syntax Error/i.test(bad.svg || ""),
      bad.ok ? (m ? "错误图含行号 line " + m[1] : "错误图但没提取到行号") : "走了 onError: " + bad.err);
    out.syntaxErrorLine = m ? Number(m[1]) : null;

    // EOF / 截断类输入的行为矩阵。实测（1.2026.10）：错误图不一定含 "Syntax Error" 字样
    // （空输入/缺 @enduml 只画源码回显），但**都带 `[From textarea (line N)]` 标记** ——
    // 这才是错误图的可靠判据（正常图没有它）。noEnduml 是例外：PlantUML 宽容地照常渲染，
    // 与桌面版行为一致，不算错误。判定标准是产品需求：真错误必须可检测，不能静默出"正常图"。
    out.eofVariants = {};
    const eofCases = {
      noEnduml: "@startuml\nclass Foo",
      empty: "",
      onlyStart: "@startuml",
      unclosedBrace: "@startuml\nclass Foo {\n@enduml",
    };
    let eofAllDetectable = true;
    for (const [name, src] of Object.entries(eofCases)) {
      const r = await render(src);
      const svg = r.svg || "";
      const lineM = r.ok && svg.match(/\[From textarea \(line (\d+)\)/);
      const isErrImg = !!lineM || /Syntax Error|ErrorText|cannot be parsed/i.test(svg);
      // noEnduml 允许宽容渲染（上游桌面版同样行为）；其余必须可检测
      const detectable = !r.ok || isErrImg || name === "noEnduml";
      if (!detectable) eofAllDetectable = false;
      out.eofVariants[name] = {
        ok: r.ok, err: r.ok ? null : String(r.err).slice(0, 160),
        errorImage: isErrImg, line: lineM ? Number(lineM[1]) : null,
        svgBytes: svg.length,
      };
      if (name === "empty") out.eofSvg = r.ok ? svg : null;
      say("eof[" + name + "] " + (r.ok ? "成功 svg=" + svg.length + "B 错误图=" + isErrImg + " 行号=" + (lineM ? lineM[1] : "无") : "onError: " + String(r.err).slice(0, 100)));
    }
    t("error.eofDetectable", eofAllDetectable,
      "截断输入均可检测（错误图带 line 标记）；noEnduml 宽容渲染属上游一致行为；明细见 eofVariants");

    // 错误图之外，正常 SVG 是否带 data-source-line（可做更细的源码↔图形映射）
    const cDoc = new DOMParser().parseFromString(c.svg || "", "image/svg+xml");
    out.sourceLineAttrs = cDoc.querySelectorAll("[data-source-line]").length;
    say("类图 SVG 带 data-source-line 的元素数：" + out.sourceLineAttrs);

    // ── 4) 并发 renderToString（README 声称内部排队；旧版挂死）──
    mark = performance.now();
    const sources = [];
    for (let i = 0; i < 5; i++) {
      sources.push("@startuml\nclass C" + i + " {\n  +字段" + i + ": int\n}\nC" + i + " <|-- D" + i + "\n@enduml");
    }
    const settled = await Promise.race([
      Promise.all(sources.map((src) => render(src))),
      new Promise((res) => setTimeout(() => res(null), 45000)),
    ]);
    out.timings.concurrent5Ms = Math.round(performance.now() - mark);
    if (settled === null) {
      t("concurrent.queue", false, "45s 内未全部返回 —— 挂死，接入层必须自己串行化");
    } else {
      const allOk = settled.every((r, i) => r.ok && r.svg.includes("C" + i));
      t("concurrent.queue", allOk, settled.length + " 个并发全部返回，" + out.timings.concurrent5Ms + "ms，" +
        (allOk ? "各自内容正确" : "有内容错乱/失败"));
    }

    // ── 5) 再渲一次热态类图（量热态耗时）──
    mark = performance.now();
    const warm = await render(classSrc);
    out.timings.warmRenderMs = Math.round(performance.now() - mark);
    t("warm.render", warm.ok, out.timings.warmRenderMs + "ms");

    out.ok = Object.values(out.tests).every((x) => x.pass);
  } catch (e) {
    say("EXCEPTION " + (e && e.stack || e));
    out.exception = String(e && e.stack || e);
  }
  return out;
})()
"""


def main() -> int:
    if not (PUML_DIR / "plantuml.js").is_file() or not (PUML_DIR / "viz-global.js").is_file():
        log("✗ PlantUML 资产不在位：先跑 node tools/fetch-plantuml.mjs")
        return 2
    chrome = find_chrome()
    if not chrome:
        log("✗ 找不到 Chrome/Edge")
        return 2
    try:
        import websocket  # noqa: F401
    except ImportError:
        log("✗ 缺少依赖：python -m pip install websocket-client")
        return 2

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    (OUT_DIR / "spike.html").write_text(
        '<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8"><title>plantuml spike</title></head>'
        "<body><h1>PlantUML spike</h1><pre id=log></pre></body></html>",
        encoding="utf-8",
    )

    server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler())
    web_port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    log(f"静态服务器 http://127.0.0.1:{web_port}（/plantuml/* → tools/plantuml）")

    dbg_port = free_port()
    profile = tempfile.mkdtemp(prefix="dgm-puml-spike-")
    proc = subprocess.Popen(
        [
            chrome,
            "--headless=new",
            f"--remote-debugging-port={dbg_port}",
            f"--user-data-dir={profile}",
            "--no-first-run",
            "--disable-gpu",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-features=CalculateNativeWinOcclusion",
            # 与三个既有探针同一开关：受限会话里渲染子进程启动即崩
            *(["--no-sandbox", "--disable-dev-shm-usage"]
              if os.environ.get("DGM_PROBE_NO_SANDBOX") == "1" else []),
            "about:blank",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    cdp = None
    result = None
    try:
        ws_url = None
        deadline = time.time() + 30
        while time.time() < deadline and ws_url is None:
            try:
                for t in http_get_json(f"http://127.0.0.1:{dbg_port}/json/list"):
                    if t.get("type") == "page" and t.get("webSocketDebuggerUrl"):
                        ws_url = t["webSocketDebuggerUrl"]
                        break
            except Exception:
                pass
            if ws_url is None:
                time.sleep(0.4)
        if ws_url is None:
            log("✗ 连不上 Chrome 调试端口（30s）")
            return 2

        os.environ["no_proxy"] = "127.0.0.1,localhost"
        os.environ["NO_PROXY"] = "127.0.0.1,localhost"
        cdp = CDP(ws_url, timeout=PROBE_TIMEOUT_S + 30)
        cdp.call("Page.enable", timeout=20)
        cdp.call("Network.enable", timeout=20)
        cdp.call("Runtime.enable", timeout=20)
        cdp.call("Page.navigate", {"url": f"http://127.0.0.1:{web_port}/spike.html"}, timeout=30)
        if not cdp.wait_event("Page.loadEventFired", 30):
            log("✗ spike 页没有触发 load 事件")
            return 2

        # 发完就轮询（不用 awaitPromise：不 resolve 时完全没有中间信息 —— canvas_probe 的教训）
        cdp.call(
            "Runtime.evaluate",
            {"expression": PROBE_JS + ".then(function(r){window.__SPIKE_RESULT=r;})"
             ".catch(function(e){window.__SPIKE_RESULT={ok:false,exception:String(e)};});"},
            timeout=20,
        )
        deadline = time.time() + PROBE_TIMEOUT_S
        while time.time() < deadline:
            raw = cdp.evaluate("JSON.stringify(window.__SPIKE_RESULT || null)", timeout=20)
            if raw and raw != "null":
                result = json.loads(raw)
                break
            time.sleep(1.0)
        if result is None:
            partial = cdp.evaluate("JSON.stringify(window.__spikeLines || [])", timeout=20)
            log("✗ 超时未拿到结论。页面进度：")
            for ln in json.loads(partial or "[]"):
                log("  " + ln)
            return 1

        # 零外部网络：所有请求必须命中本机
        external = []
        for ev in cdp.seen("Network.requestWillBeSent"):
            url = (ev or {}).get("request", {}).get("url", "")
            if url and not url.startswith(f"http://127.0.0.1:{web_port}/") and not url.startswith("data:"):
                external.append(url)
        result["externalRequests"] = external
        result["tests"]["network.localOnly"] = {
            "pass": not external,
            "detail": "全部请求命中本机" if not external else "; ".join(external[:5]),
        }
        result["ok"] = result.get("ok", False) and not external

        # 页面 console 错误一并记录（TeaVM 引擎崩溃会打到这里）
        console_errors = []
        for ev in cdp.seen("Runtime.consoleAPICalled"):
            if (ev or {}).get("type") == "error":
                console_errors.append(" ".join(str(a.get("value", "")) for a in ev.get("args", [])))
        result["consoleErrors"] = console_errors

        for ln in result.get("lines", []):
            log("  " + ln)
        log("")
        log("计时（本机 headless Chromium，单次冷启动）：")
        for k, v in result.get("timings", {}).items():
            log(f"  {k}: {v}ms")
        if external:
            log("✗ 外部网络请求：" + "; ".join(external))
        if console_errors:
            log("页面 console.error：")
            for e in console_errors[:5]:
                log("  " + e[:200])

        # SVG 产物落盘（人工目检用）
        for key, name in [("classSvg", "class.svg"), ("sequenceSvg", "sequence.svg"),
                          ("badSvg", "syntax-error.svg"), ("eofSvg", "eof.svg")]:
            if result.get(key):
                (OUT_DIR / name).write_text(result[key], encoding="utf-8")
        report = {k: v for k, v in result.items()
                  if k not in ("classSvg", "sequenceSvg", "badSvg", "eofSvg")}
        (OUT_DIR / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        log(f"\n报告与 SVG 落在 {OUT_DIR.relative_to(ROOT)}/")
        return 0 if result.get("ok") else 1
    finally:
        if cdp:
            cdp.close()
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
        server.shutdown()


if __name__ == "__main__":
    raise SystemExit(main())