#!/usr/bin/env python
"""PlantUML 接入探针：验证**产品适配层**（ui/js/plantuml.js + validate.js 的 plantuml 分支）
在真实引擎上真的工作 —— spike（plantuml_spike.py）验引擎本身，这里验我们写的那层。

    python tools/dev/plantuml_probe.py

验四件事：
1. DGM.plantuml.renderSvg 对合法类图/时序图返回 SVG（单例懒加载 + 探测渲染真的就绪）；
2. 错误图不上舞台：坏源码抛结构化错误，describeError 抽出正确行号（[From textarea (line N)]）；
3. DGM.validate.run("plantuml", …)：合法判通过（非 degraded）、坏源码判失败且带行号；
4. 零外部网络（local-first）。

做法与 plantuml_spike 同一套：本机 HTTP 供 /plantuml/*（tools/plantuml）与 /js/*（ui/js），
CDP 驱动本机 Chrome/Edge。退出码：0 = 全部通过；1 = 有断言失败；2 = 环境缺件。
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
JS_DIR = ROOT / "ui" / "js"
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
            clean = path.split("?", 1)[0].split("#", 1)[0]
            if clean.startswith("/plantuml/"):
                return str(PUML_DIR / clean[len("/plantuml/"):])
            if clean.startswith("/js/"):
                return str(JS_DIR / clean[len("/js/"):])
            return super().translate_path(path)

        def guess_type(self, path):
            for ext, mime in MIME.items():
                if path.endswith(ext):
                    return mime
            return super().guess_type(path)

        def log_message(self, *a):
            pass

    return Handler


# 页面内断言：加载真实的产品脚本（i18n → plantuml → validate），不重写第二套逻辑。
PROBE_JS = r"""
(async () => {
  const lines = [];
  const say = (s) => { lines.push(s); window.__spikeLines = lines; };
  const out = { ok: false, lines, tests: {} };
  const t = (name, pass, detail) => {
    out.tests[name] = { pass: !!pass, detail: detail || "" };
    say((pass ? "PASS " : "FAIL ") + name + (detail ? " — " + detail : ""));
  };
  try {
    t("adapter.loaded", !!window.DGM && !!DGM.plantuml && !!DGM.validate, "DGM.plantuml / DGM.validate 就位");

    // 1) 合法类图（中文 + 继承 + 组合）
    const classSrc = "@startuml\nclass 动物 {\n  +名字: String\n  +发声()\n}\nclass 狗 {\n  +吠叫()\n}\nclass 引擎 {\n  +马力: int\n}\n动物 <|-- 狗\n狗 *-- 引擎\n@enduml";
    const svg = await DGM.plantuml.renderSvg(classSrc);
    out.classSvg = svg;
    t("render.class", /<svg[\s>]/.test(svg) && /动物/.test(svg) && !/\[From textarea/.test(svg),
      (svg || "").length + " bytes，含中文类名，非错误图");
    t("adapter.ready", DGM.plantuml.isReady() === true, "isReady=true");

    // 2) 时序图
    const seq = await DGM.plantuml.renderSvg("@startuml\n用户 -> 网关: HTTPS 请求\n网关 --> 用户: 200 OK\n@enduml");
    out.sequenceSvg = seq;
    t("render.sequence", /<svg[\s>]/.test(seq) && /HTTPS/.test(seq), (seq || "").length + " bytes");

    // 3) 坏源码：必须抛结构化错误（错误图不冒充成功），行号 = 2
    let thrown = null;
    try {
      await DGM.plantuml.renderSvg("@startuml\ntotallyBogusKeyword Foo Bar\n@enduml");
    } catch (e) { thrown = e; }
    const d = thrown && DGM.plantuml.describeError(thrown.message);
    t("error.structured", !!thrown && !!d && d.line === 2 && /Syntax Error/i.test(d.text),
      d ? "line " + d.line + "：" + d.text.slice(0, 60) : "没抛错（错误图冒充成功）");

    // 4) 缓存：同一份正文第二次渲染应命中缓存（返回同一字符串）
    const again = await DGM.plantuml.renderSvg(classSrc);
    t("render.cache", again === svg, "同正文重渲染命中缓存");

    // 5) 校验层：合法 → ok 且非 degraded；坏 → !ok 且带行号
    const good = await DGM.validate.run("plantuml", classSrc);
    t("validate.good", good.ok === true && good.degraded === false && good.issues.length === 0,
      JSON.stringify(good).slice(0, 80));
    const bad = await DGM.validate.run("plantuml", "@startuml\ntotallyBogusKeyword Foo Bar\n@enduml");
    t("validate.bad", bad.ok === false && bad.degraded === false && bad.issues.length > 0 && bad.issues[0].line === 2,
      JSON.stringify(bad).slice(0, 120));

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
    if not (JS_DIR / "plantuml.js").is_file():
        log("✗ ui/js/plantuml.js 不在位")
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
    # 承载页：只加载产品脚本本身（i18n 提供 t()；plantuml/validate 是被测对象）
    (OUT_DIR / "probe.html").write_text(
        '<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8"><title>plantuml probe</title></head>'
        '<body><script charset="utf-8" src="/js/i18n.js"></script>'
        '<script charset="utf-8" src="/js/plantuml.js"></script>'
        '<script charset="utf-8" src="/js/validate.js"></script></body></html>',
        encoding="utf-8",
    )

    server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler())
    web_port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    log(f"静态服务器 http://127.0.0.1:{web_port}（/plantuml/* → tools/plantuml，/js/* → ui/js）")

    dbg_port = free_port()
    profile = tempfile.mkdtemp(prefix="dgm-puml-probe-")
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
        cdp.call("Page.navigate", {"url": f"http://127.0.0.1:{web_port}/probe.html"}, timeout=30)
        if not cdp.wait_event("Page.loadEventFired", 30):
            log("✗ 探针页没有触发 load 事件")
            return 2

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

        console_errors = []
        for ev in cdp.seen("Runtime.consoleAPICalled"):
            if (ev or {}).get("type") == "error":
                console_errors.append(" ".join(str(a.get("value", "")) for a in ev.get("args", [])))
        result["consoleErrors"] = console_errors

        for ln in result.get("lines", []):
            log("  " + ln)
        if external:
            log("✗ 外部网络请求：" + "; ".join(external))
        if console_errors:
            log("页面 console.error：")
            for e in console_errors[:5]:
                log("  " + e[:200])

        report = {k: v for k, v in result.items() if k not in ("classSvg", "sequenceSvg")}
        (OUT_DIR / "probe-report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        log(f"\n报告落在 {OUT_DIR.relative_to(ROOT)}/probe-report.json")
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