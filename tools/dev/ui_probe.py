#!/usr/bin/env python
"""UI 探针：在浏览器原型（mock 后端）里验证「整窗交互是活的」。

    python tools/dev/ui_probe.py

复现「主窗口菜单全部无响应」这类全局性死亡：它没法在沙箱里点真窗口，
但 mock 后端让 ui/index.html 能在普通 Chrome 里跑 —— 启动错误、事件绑定
失败、透明遮罩挡点击，都能在这里现形。

做法（坑都踩过，别改回去）：
1. 简单 HTTP serve ui/（无 __TAURI__ ⇒ ipc.js 自动启用 mock 后端）；
2. CDP 驱动本机 Chrome（headless + 反后台节流四开关 —— 见 canvas_probe.py 的注释）；
3. 收 Runtime 的 console / exception 事件（启动错误第一时间现形）；
4. 程序化点击菜单 / 标签，断言弹出物真的出现 —— 「点了没反应」当场复现。
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
UI = ROOT / "ui"
SHOTS = ROOT / "ui" / ".shots"

sys.path.insert(0, str(ROOT / "tools" / "dev"))
from canvas_probe import CHROME_CANDIDATES, Cdp as CDP, find_chrome, free_port  # noqa: E402


def log(msg: str = "") -> None:
    print(msg, flush=True)


# C2 画布生命周期回归用的承载页**协议桩**（见 ui_probe 主流程里的断言 C-L1~C-L3）。
#
# 为什么用桩而不是真引擎：C2 要验的是 `ui/js/canvas.js` 的**生命周期逻辑** ——
# ready 状态是否被误重置、切换/关闭后会不会残留旧载荷 —— 这正是 v3.8.12/.13
# 连修两次的根因。真 drawio 引擎在 headless 下又重又晃；而 canvas.js 与承载页的
# 唯一接口就是 `__hostQueue` / `__apply`（契约写在 tools/drawio-host/host.html 注释里），
# 用一个按同一契约应答的桩就能**确定性地**驱动并判定这三条路径。
# 桩行为对齐真实承载页：ready 只发一次、load 后异步回 flush/export、descriptor 走引擎转换。
CANVAS_STUB_HOST = """<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8"></head><body><script>
(function () {
  var queue = [];
  window.__hostQueue = queue;
  // 代际令牌（审计 2026-11-03 M-27）：与 __hostQueue 同下标并排，契约见
  // tools/drawio-host/host.html 的注释块。桩按真实承载页那样**每次入队都记一份**，
  // 这样外壳的代际过滤在桩上也能被真实地驱动。
  window.__hostEpochs = [];
  window.__hostEpoch = 0;
  function push(obj) {
    queue.push(JSON.stringify(obj));
    if (!Array.isArray(window.__hostEpochs)) { window.__hostEpochs = []; }
    window.__hostEpochs.push(window.__hostEpoch || 0);
  }
  // 驱动侧专用：按**指定代际**注入一条事件（用来复现「上一份文档的迟到 autosave」）。
  window.__pushRaw = function (obj, epoch) {
    queue.push(JSON.stringify(obj));
    if (!Array.isArray(window.__hostEpochs)) { window.__hostEpochs = []; }
    window.__hostEpochs.push(typeof epoch === "number" ? epoch : (window.__hostEpoch || 0));
  };
  // 驱动侧（宿主窗口）可以直接改这个数组断言「最后一次收到谁」，不必依赖引擎。
  window.__lastLoad = "";
  // 记录收到过的动作序列（type → 载荷摘要），供「切标签不残留」断言核对。
  window.__actions = [];
  // 模拟真实承载页的**启动握手**：ready 在页面加载后**自行**发一次（不受 load 驱动），
  // drawio 是这么做的，canvas.js 也正是靠它把 pending 里的指令 flush 下去 ——
  // 若像旧实现那样只在收到 load 后才发 ready，就复刻了「第二次载入卡在 pending」的死锁。
  setTimeout(function () {
    if (!window.__readySent) {
      window.__readySent = true;
      push({ event: "ready" });
    }
  }, 20);
  window.__apply = function (str) {
    var msg;
    try { msg = JSON.parse(str); } catch (e) { msg = { action: "raw", data: str }; }
    window.__actions.push({ action: msg.action, xml: msg.xml || "", data: (msg.descriptor && msg.descriptor.data) || "" });
    if (msg.action === "load") {
      if (msg.xml) window.__lastLoad = msg.xml;
      if (msg.descriptor) window.__lastLoad = msg.descriptor.data;   // 引擎转换：记录待转源码
      if (msg.descriptor) {
        // 模拟「Mermaid 源码经引擎导入器转成 mxfile」：把源码包进 xml 里带标记回来。
        setTimeout(function () {
          push({
            event: "export", format: "xml",
            xml: '<mxfile><diagram>DBG:' + msg.descriptor.data + '</diagram></mxfile>',
          });
        }, 30);
      } else {
        // 真实 drawio 载入完成会回 {"event":"load"} —— 这是外壳翻代际的**确认点**
        // （审计 M-27）。桩必须照发，否则外壳永远等不到 ack，只能走兜底超时。
        setTimeout(function () { push({ event: "load" }); }, 10);
      }
    } else if (msg.action === "export") {
      setTimeout(function () {
        push({
          event: "export", format: "xml",
          xml: '<mxfile><diagram>DBG:' + (window.__lastLoad || "") + '</diagram></mxfile>',
        });
      }, 20);
    } else if (msg.action === "setScene") {
      window.__lastLoad = msg.scene || "";
      // 真实 Excalidraw 承载页载入完成会 report('loaded')（见 excalidraw-host/index.html）
      setTimeout(function () { push({ event: "loaded" }); }, 10);
      setTimeout(function () {
        push({ event: "scene", elements: [], appState: {}, files: {} });
      }, 20);
    } else if (msg.action === "getScene") {
      setTimeout(function () {
        push({ event: "scene", elements: [], appState: {}, files: {} });
      }, 20);
    }
  };
})();
</script></body></html>"""


def serve_ui() -> tuple[ThreadingHTTPServer, int]:
    # 原型按需用到的**随包资产**（在 ui/ 之外）。真实应用由 `dgm://` 协议按
    # `crates/assets::resolve` 提供；这里只映射用得上的那几个 —— ELK 离线包是
    # Mermaid 布局的依赖（`/mermaid-elk/mermaid-layout-elk.esm.js`），
    # 启动预热与"切到 elk"两条路都要能真的 import 到它。
    mounts = ("mermaid-elk",)
    assets_root = (ROOT / "assets").resolve()
    # C2 画布生命周期回归：把 drawio / excalidraw 的承载页临时换成协议桩。
    #（真机里这两个路径由 crates/assets::resolve 指到汇出的承载页；这里页内
    #  没有它们，直接由桩应答，避免加载重引擎 —— 目的见 CANVAS_STUB_HOST 注释。）
    canvas_stubs = {
        "/drawio/host.html": CANVAS_STUB_HOST,
        "/excalidraw/index.html": CANVAS_STUB_HOST,
        "/excalidraw/": CANVAS_STUB_HOST,
    }

    class H(SimpleHTTPRequestHandler):
        def __init__(self, *a, **kw):
            super().__init__(*a, directory=str(UI), **kw)

        def translate_path(self, path):
            for m in mounts:
                if path.startswith(f"/{m}/"):
                    p = (ROOT / "assets" / path.lstrip("/")).resolve()
                    # 只放行 assets/ 里面（`..` 之类不许越出去）
                    if str(p).startswith(str(assets_root)):
                        return str(p)
            return super().translate_path(path)

        def do_GET(self):  # noqa: N802
            path = self.path.split("?", 1)[0].split("#", 1)[0]
            for prefix, body in canvas_stubs.items():
                if path == prefix:
                    data = body.encode("utf-8")
                    self.send_response(200)
                    self.send_header("content-type", "text/html; charset=utf-8")
                    self.send_header("cache-control", "no-store")
                    self.send_header("content-length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
            return super().do_GET()

        def log_message(self, *args):  # 静音
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, srv.server_address[1]


# 截屏框选 overlay（ui/capture.html）的桩：capture.js 起步就要 window.__TAURI__
# （真实应用靠 withGlobalTauri 注入），探针里给一份最小的，只实现它用到的两个命令。
# 冻结帧用页面自己画的 1600×1200 canvas 当 PNG —— 真实尺寸是这条断言的前提：
# 1×1 的图会被 capture.js 的"太小"判据（`w * scale < 8`）拦下，测不到主路径。
CAPTURE_STUB = """(function () {
  window.__calls = [];
  window.__events = [];
  ["mousedown", "mousemove", "mouseup", "dragstart", "dragend"].forEach(function (t) {
    document.addEventListener(t, function (e) {
      window.__events.push(t + ":" + Math.round(e.clientX) + "," + Math.round(e.clientY));
    }, true);
  });
  function frame() {
    var c = document.createElement("canvas");
    c.width = 1600; c.height = 1200;
    var g = c.getContext("2d");
    g.fillStyle = "#335"; g.fillRect(0, 0, 1600, 1200);
    return c.toDataURL("image/png");
  }
  window.__TAURI__ = {
    core: {
      invoke: async function (cmd, args) {
        window.__calls.push([cmd, args]);
        if (cmd === "vision_frame") {
          return { monitor: { id: "probe", width: 1600, height: 1200, x: 0, y: 0, scale: 1, is_primary: true },
                   data_url: frame() };
        }
        return null;
      }
    },
    event: { listen: async function () { return function () {}; } }
  };
})();
"""


def capture_overlay_check(cdp, ui_port: int, timeout: float = 20.0) -> list[str]:
    """截屏框选的拖拽回归：按下 → 拖出矩形 → 松手，必须真的发出 `vision_crop`。

    2026-11-07 用户实测症状：「第一次按下只画出一个很小的矩形，然后可以正常画矩形，
    但画完之后没反应」。根因是冻结帧 `<img>` 默认 `draggable`：拖动超过阈值后浏览器
    接管成**原生图片拖拽**（dragstart），此后 mousemove / mouseup 一律不再派发 ——
    框停在起笔那一小块，mouseup 永不触发 ⇒ `finish()` 不执行 ⇒ 永远没有 vision_crop；
    而松手之后单纯移动鼠标反而继续拉框（dragging 还是 true），看着"像是能画"。

    只能走 CDP `Input` 域复现：`element.dispatchEvent(new MouseEvent(...))` 是合成事件，
    浏览器不会起原生拖拽，这条缺陷在那种写法下根本现不了形。

    注意：**会把页面导航走**（capture.html 取代 index.html），所以只在 main() 的
    最后一步调用。
    """
    fails: list[str] = []

    def ev(expr: str, wait: float = timeout):
        return cdp.evaluate(expr, timeout=wait)

    def wait_true(expr: str, wait: float = 10.0, step: float = 0.2) -> bool:
        end = time.time() + wait
        while time.time() < end:
            try:
                if ev(expr, wait=max(1.0, end - time.time())):
                    return True
            except Exception:
                pass
            time.sleep(step)
        return False

    # 与桩里 1600×1200 的冻结帧同比例（4:3），这样两个轴的 scale 相等，期望矩形可以精确比对
    cdp.call("Page.addScriptToEvaluateOnNewDocument", {"source": CAPTURE_STUB})
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        {"width": 800, "height": 600, "deviceScaleFactor": 1, "mobile": False},
    )
    cdp.call("Page.navigate", {"url": f"http://127.0.0.1:{ui_port}/capture.html"})

    if not wait_true(
        "!!(window.__calls && window.__calls.some(function (c) { return c[0] === 'vision_frame'; })"
        " && document.getElementById('shot') && document.getElementById('shot').naturalWidth > 1)"
    ):
        fails.append("截屏 overlay 起不来：vision_frame 没回，或冻结帧没解码（img.naturalWidth ≤ 1）")
        return fails

    geo = json.loads(
        ev(
            "var i = document.getElementById('shot');"
            "JSON.stringify({nw: i.naturalWidth, cw: i.clientWidth, nh: i.naturalHeight, ch: i.clientHeight})"
        )
        or "{}"
    )
    nw, cw = geo.get("nw") or 0, geo.get("cw") or 1
    nh, ch = geo.get("nh") or 0, geo.get("ch") or 1
    if not (nw > 1 and nh > 1):
        fails.append(f"冻结帧尺寸不对：{geo!r}")
        return fails
    sx, sy = nw / cw, nh / ch

    def press() -> None:
        cdp.call(
            "Input.dispatchMouseEvent",
            {"type": "mousePressed", "x": 200, "y": 200, "button": "left", "buttons": 1, "clickCount": 1},
        )

    def move(x: float, y: float, held: bool) -> None:
        cdp.call(
            "Input.dispatchMouseEvent",
            {
                "type": "mouseMoved",
                "x": x,
                "y": y,
                # 按住时必须带 button="left"（真实浏览器 / Puppeteer 就是这个口径）。
                # 只给 buttons=1 的 mouseMoved 不会让 Chromium 接管成原生拖拽 ——
                # 这条缺陷会因此假绿，断言等于没写（2026-11-07 实测）。
                "button": "left" if held else "none",
                "buttons": 1 if held else 0,
            },
        )

    move(200, 200, False)
    press()
    for i in range(1, 11):
        move(200 + i * 30, 200 + i * 20, True)
    cdp.call(
        "Input.dispatchMouseEvent",
        {"type": "mouseReleased", "x": 500, "y": 400, "button": "left", "buttons": 0, "clickCount": 1},
    )

    wait_true("window.__calls.some(function (c) { return c[0] === 'vision_crop'; })", wait=5.0)

    got = json.loads(
        ev(
            "JSON.stringify({"
            "  calls: window.__calls,"
            "  drags: window.__events.filter(function (e) { return e.indexOf('dragstart') === 0; })"
            "})"
        )
        or "{}"
    )
    calls = got.get("calls") or []
    drags = got.get("drags") or []
    crops = [c for c in calls if c and c[0] == "vision_crop"]
    if drags:
        fails.append(f"截屏框选起了原生拖拽（mousemove/mouseup 会随之断流）：{drags!r}")
    if not crops:
        fails.append(
            "截屏框选松手后没有发出 vision_crop（「画完之后没反应」复现）："
            f"收到的命令={calls!r}"
        )
        return fails
    rect = ((crops[0][1] or {}).get("rect")) or {}
    want = {
        "x": round(200 * sx),
        "y": round(200 * sy),
        "w": round(300 * sx),
        "h": round(200 * sy),
    }
    if any(abs((rect.get(k) or 0) - v) > 1 for k, v in want.items()):
        fails.append(f"框选矩形换算成物理像素不对：期望 {want!r}，实际 {rect!r}（scale {sx:.3f}×{sy:.3f}）")
    if not fails:
        log(f"截屏框选：拖拽完成 → vision_crop {rect!r}（scale {sx:.2f}×{sy:.2f}）✓")
    return fails


def main() -> int:
    chrome = find_chrome()
    if not chrome:
        log("✗ 找不到 Chrome/Edge")
        return 2
    srv, ui_port = serve_ui()
    dbg_port = free_port()
    # 本机有系统代理：127.0.0.1 必须显式绕过，否则连自己的 CDP 端口都会走代理然后失败
    no_proxy = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    user_data = tempfile.mkdtemp(prefix="dgm-uiprobe-")
    proc = subprocess.Popen(
        [
            chrome,
            "--headless=new",
            f"--remote-debugging-port={dbg_port}",
            f"--user-data-dir={user_data}",
            "--no-first-run",
            "--disable-gpu",
            # 反后台节流四开关（headless 也吃这套）
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-features=CalculateNativeWinOcclusion",
            # 受限会话（agent 沙箱 / 作业对象）里 Chrome 的渲染子进程会启动即崩，
            # 探针随后连不上 CDP、返回 2，被 check.mjs 归成"跳过"—— 环境越受限，
            # 越容易把"没测"看成"没事"（审计 2026-11-03 G-5）。
            # 与 canvas_probe / excalidraw_probe 同一个开关：普通桌面不需要，
            # 只在 DGM_PROBE_NO_SANDBOX=1 时加。
            *(["--no-sandbox", "--disable-dev-shm-usage"]
              if os.environ.get("DGM_PROBE_NO_SANDBOX") == "1" else []),
            "about:blank",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    cdp = None
    fails: list[str] = []
    errors: list[str] = []
    try:
        # 等 devtools 端口起来
        ws_url = None
        for _ in range(50):
            try:
                import websocket  # noqa: F401

                with no_proxy.open(
                    f"http://127.0.0.1:{dbg_port}/json", timeout=1
                ) as r:
                    tabs = json.loads(r.read().decode())
                # /json 第一个可能是扩展后台页 —— 只挑真页面（about:blank 优先）
                pages = sorted(
                    [t for t in tabs if t.get("webSocketDebuggerUrl") and t.get("type") == "page"
                     and not str(t.get("url", "")).startswith("chrome-extension://")],
                    key=lambda t: 0 if t.get("url") == "about:blank" else 1,
                )
                if pages:
                    ws_url = pages[0]["webSocketDebuggerUrl"]
                    break
            except Exception:
                time.sleep(0.2)
        if not ws_url:
            log("✗ CDP 端口一直没起来")
            return 2
        # 60s 而不是 30s：check.mjs 的**第 4 步是 `cargo check --workspace --all-targets`**，
        # 冷编译刚跑完就 spawn Chrome 时，渲染进程会被 CPU 抢得暂时不回应 —— 30s 会撞
        # `CDP 等回包超时`，而整套断言其实一条都还没跑（2026-11-03 实测：单跑 128s 全绿，
        # 紧接着冷编译跑就 60s 超时）。抬高上限即可，不是断言问题。
        cdp = CDP(ws_url, timeout=60)
        cdp.send("Runtime.enable")
        cdp.send("Page.enable")
        cdp.send(
            "Emulation.setDeviceMetricsOverride",
            {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False},
        )

        # 收错误（按需 pump 几秒；事件会被 CDP 类攒进 _events，最后用 seen() 取）
        def drain(sec: float) -> None:
            end = time.time() + sec
            while time.time() < end:
                cdp.pump(timeout=min(0.5, max(0.05, end - time.time())))

        cdp.send("Page.navigate", {"url": f"http://127.0.0.1:{ui_port}/index.html"})

        def ev(expr: str, timeout: float = 20):
            # `timeout` 可调：有的断言块内部自己要等几秒（例如画布代际握手要等 iframe
            # 启动 + 桩回 load + 120ms 轮询），外面这层 20s 的默认值会把它们掐掉 ——
            # 而且报出来是 `CDP 等回包超时`，看着像浏览器死了，实际是预算不够。
            r = cdp.call(
                "Runtime.evaluate",
                {"expression": expr, "returnByValue": True, "awaitPromise": True},
                timeout=timeout,
            )
            res = (r or {}).get("result", {})
            if res.get("subtype") == "error":
                errors.append("eval-error: " + str(res.get("description"))[:400])
                return None
            return res.get("value")

        def wait_boot(timeout: float = 30.0) -> bool:
            """等到页面真的 boot 完（`DGM` 就绪 + 菜单栏已渲染）再开始断言。

            这里原来是固定 `drain(4.0)`，注释还写着"mock 后端零延迟，4s 足够" ——
            但 4 秒里还要下载并解析 5.5MB 的 `vendor/mermaid.min.js`（它是个
            **阻塞式** `<script>`）：本机冷启动实测 >4s，4 秒时页面还停在
            `readyState=loading`、`document.scripts.length=1`、`DGM` 是
            `undefined`。之后每条断言都拿到 `None`，探针最后崩在
            `json.loads(None)` 上 —— 报出来却像"UI 死了"，把产品代码当凶手。
            改成按条件等：条件满足就立刻往下走（快机器不会被白等 4 秒）。
            """
            deadline = time.time() + timeout
            while time.time() < deadline:
                drain(0.25)
                try:
                    ok = ev(
                        "typeof window.DGM === 'object'"
                        " && !!document.querySelector('#menubar > *')"
                    )
                except Exception:
                    ok = False
                if ok:
                    return True
            return False

        if not wait_boot():
            log("✗ 页面 30s 内没有 boot 完（DGM 未就绪 / 菜单栏为空）")
            return 2

        # ---- 诊断：页面到底加载成什么样 ----
        info = ev("JSON.stringify({href: location.href, dgm: typeof window.DGM, "
                  "bodyLen: document.body ? document.body.innerHTML.length : -1, "
                  "scripts: document.scripts.length, "
                  "title: document.title})")
        log(f"页面状态: {info}")

        # ---- 断言 1：boot 走完（boot:done 由 main.js 打点；mock 下 note 走 console） ----
        menus = ev("document.querySelectorAll('#menubar > *').length")
        tabs = ev("document.querySelectorAll('#tabs .tab').length")
        vms = ev("document.querySelectorAll('#viewmodes button').length")
        body_rows = ev("getComputedStyle(document.body).cursor")
        log(f"菜单项: {menus} | 标签: {tabs} | 视图模式按钮: {vms} | cursor: {body_rows}")

        # ---- 断言 1b：默认布局 —— 侧栏必须**默认收起**（2026-10-12 拍板：画布优先），
        # 活动栏保留（它是重新打开侧栏的入口）。此断言必须在任何 patchSettings 之前跑。
        fresh = ev(
            "JSON.stringify({"
            "  noSidebar: document.body.classList.contains('no-sidebar'),"
            "  sideW: document.querySelector('#sidebar').getBoundingClientRect().width,"
            "  actW: document.querySelector('#activitybar').getBoundingClientRect().width,"
            "  pref: DGM.state.settings.panels.sidebar"
            "})"
        )
        log(f"默认布局: {fresh}")
        try:
            ff = json.loads(fresh or "{}")
            if not ff.get("noSidebar"):
                fails.append("侧栏应默认收起（body 缺 no-sidebar 类）")
            if ff.get("sideW") not in (0, 0.0):
                fails.append(f"侧栏默认宽度应为 0，实际 {ff.get('sideW')}")
            if not (isinstance(ff.get("actW"), (int, float)) and ff.get("actW") > 0):
                fails.append(f"活动栏应保留（重新打开侧栏的入口），实际宽 {ff.get('actW')}")
            if ff.get("pref") is not False:
                fails.append(f"panels.sidebar 默认应为 false，实际 {ff.get('pref')}")
        except Exception as e:
            log(f"（断言 1b 解析失败：{e}）")
        # 后面的断言要在「侧栏打开」的状态下跑 —— 显式打开，别依赖默认值
        ev(
            "(async () => {"
            "  await DGM.state.patchSettings({ panels: { sidebar: true } });"
            "  DGM.shell.render();"
            "})()"
        )
        drain(0.3)

        # ---- 断言 2：遮罩是否挡住了全窗（透明但可命中的元素）----
        hit = ev(
            "(() => { const b = document.querySelector('#menubar'); "
            "if (!b) return 'no-menubar'; "
            "const r = b.getBoundingClientRect(); "
            "const el = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2); "
            "return el ? (el.closest('#menubar') ? 'ok' : 'blocked-by:' + el.id + '.' + el.className) : 'offscreen'; })()"
        )
        log(f"菜单可命中: {hit}")
        if hit != "ok":
            fails.append(f"菜单被挡/不可命中: {hit}")

        # ---- 断言 3：程序化点菜单，弹出物要出现 ----
        opened = ev(
            "(() => { const b = document.querySelector('#menubar > *'); "
            "if (!b) return false; b.click(); "
            "const p = document.querySelector('#menubar .menu.open, #menubar [data-open], .menu-drop'); "
            "const anyPop = !!document.querySelector('#pop:not([hidden]), .menu.open, [data-menu-open]'); "
            "return anyPop; })()"
        )
        log(f"点击菜单后弹出: {opened}")
        if not opened:
            fails.append("点击菜单没有弹出具 —— 「点了没反应」复现")

        # ---- 断言 4：关闭按钮链路（mock 下 win.close 是 no-op，只验 quit 确认框弹出）----
        # 有脏文档时应弹确认；无脏文档直接走 close。这里只验按钮监听器活着：
        ev("document.querySelectorAll('#tabs .tab .x').forEach(x => x.remove())")  # 避免误点
        # ---- 断言 4b：源码窗格比例规则（默认 1/3，夹 1/4–1/2，旧默认 46 归一）----
        ratios = ev(
            "(async () => {"
            "  const out = {};"
            "  const get = () => parseFloat(DGM.state && getSplitVar()) ;"
            "  function getSplitVar(){ return document.querySelector('#split').style.getPropertyValue('--split-src'); }"
            "  out.initial = getSplitVar();"
            "  await DGM.state.patchSettings({ panels: { split_src: 80 } });"
            "  DGM.shell.applyLayoutVars(); out.over50 = getSplitVar();"
            "  await DGM.state.patchSettings({ panels: { split_src: 10 } });"
            "  DGM.shell.applyLayoutVars(); out.under25 = getSplitVar();"
            "  await DGM.state.patchSettings({ panels: { split_src: 46 } });"
            "  DGM.shell.applyLayoutVars(); out.legacy46 = getSplitVar();"
            "  await DGM.state.patchSettings({ panels: { split_src: 33 } });"
            "  DGM.shell.applyLayoutVars();"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"分屏比例规则: {ratios}")
        try:
            r = json.loads(ratios or "{}")
            if not str(r.get("initial", "")).startswith("33"):
                fails.append(f"分屏默认应为 33%，实际 {r.get('initial')}")
            if not str(r.get("over50", "")).startswith("50"):
                fails.append(f"超过 50 应夹到 50，实际 {r.get('over50')}")
            if not str(r.get("under25", "")).startswith("25"):
                fails.append(f"低于 25 应夹到 25，实际 {r.get('under25')}")
            # 46 的归一化只在 state.load() 做一次；applyLayoutVars 里不能归一，
            # 否则用户真拖到 46% 会被抹掉 —— 这里断言"46 原样保留"
            if not str(r.get("legacy46", "")).startswith("46"):
                fails.append(f"applyLayoutVars 不应改写 46，实际 {r.get('legacy46')}")
        except Exception as e:
            log(f"（比例断言解析失败：{e}）")

        # ---- 断言 4b：DOT 预览真的出图（graphviz 加载器 / vendor 资产路径的回归门）----
        # 3.5.2–3.6.0 的实况：graphviz-loader.js 从 index.html 内联外置成 js/ 下的文件后，
        # `import("./vendor/graphviz.js")` 被按**模块自身**的 URL 解析成 `/js/vendor/graphviz.js`
        # （不存在）⇒ 加载器当场 catch、只留一条 console.warn ⇒ 探针全绿、而 DOT 预览全砖，
        # 报错文案还把原因写成「file:// 拦截 ES 模块」（用户先发现的）。
        # 两条正面证据钉住它：舞台的 `data-engine` 必须是 dot，SVG 里必须有 graphviz 自己的
        # `#graph0` / `g.node` —— 只看 `#canvas-stage svg` 会被上一个文档残留的 SVG 骗过。
        dot_check = ev(
            "(async () => {"
            "  await window.DGMGraphvizReady;"
            "  const d = await DGM.state.newDoc('dot');"
            "  if (DGM.state.active !== d.id) await DGM.state.activateDoc(d.id);"
            "  DGM.editor.loadActive();"
            "  await DGM.preview.render();"
            "  const stage = document.querySelector('#canvas-stage');"
            "  const svg = stage ? stage.querySelector('svg') : null;"
            "  return JSON.stringify({"
            "    engine: stage ? stage.dataset.engine : null,"
            "    hasSvg: !!svg,"
            "    graph0: !!svg && !!svg.querySelector('#graph0'),"
            "    nodes: svg ? svg.querySelectorAll('g.node').length : 0,"
            "    gv: typeof window.DGMGraphviz,"
            "    loadErr: window.DGMGraphvizError || null"
            "  });"
            "})()"
        )
        log(f"DOT 预览: {dot_check}")
        try:
            dc = json.loads(dot_check or "{}")
            if dc.get("gv") != "object":
                fails.append(f"graphviz 模块没加载（DGMGraphviz={dc.get('gv')}）：{dc.get('loadErr')}")
            elif dc.get("engine") != "dot" or not dc.get("graph0") or not dc.get("nodes"):
                fails.append(f"DOT 文档没渲染出 graphviz 的图：{dot_check}")
        except Exception as e:
            fails.append(f"DOT 预览断言解析失败：{e} / {dot_check}")

        # ---- 断言 4b2：清空正文后粘贴新图 → 必须重新适应视图 ----
        # 2026-11-13 用户问的正是这条：`fittedFor` 原来只在换文档 / 关文档时作废，
        # 所以"原本有图 → 清空（空文档占位）→ 粘贴新代码"会沿用旧图的缩放与位置。
        # 实测旧行为：旧图放大到 16x 后粘一张 21 节点的图 ⇒ 3483×29411 px、左上角在视口外。
        # 断言两条：空占位后重挂的图必须落在视口内；期间用户调过的缩放必须被重新适应。
        fit_clear = ev(
            "(async () => {"
            "  const d = await DGM.state.newDoc('mermaid');"
            "  if (DGM.state.active !== d.id) await DGM.state.activateDoc(d.id);"
            "  const settle = async () => {"
            "    for (let i = 0; i < 80; i++) {"
            "      const st = document.querySelector('#canvas-stage');"
            "      if (st && !st.querySelector('.preview-loading')"
            "          && (st.querySelector('svg') || st.querySelector('.preview-error, .preview-note'))) return;"
            "      await new Promise(r => setTimeout(r, 100));"
            "    }"
            "  };"
            "  const set = async (body) => {"
            "    await DGM.state.setBodyNow(d.id, body);"
            "    DGM.editor.loadActive();"
            "    await DGM.preview.render();"
            "    await settle();"
            "  };"
            "  const prev = DGM.state.active;"
            "  await set('graph TD\\n  A[Start] --> B[End]');"
            "  const fitZoom = DGM.state.ui.zoom;"
            "  for (let i = 0; i < 8; i++) DGM.preview.zoomIn();"
            "  const userZoom = DGM.state.ui.zoom;"
            "  await set('');"
            "  const empty = !DGM.preview.hasContent();"
            "  const big = ['graph TD'];"
            "  for (let i = 0; i < 20; i++) big.push('  N' + i + '[Node ' + i + '] --> N' + (i + 1) + '[Node ' + (i + 1) + ']');"
            "  await set(big.join('\\n'));"
            "  const svg = document.querySelector('#canvas-stage svg');"
            "  const v = document.querySelector('#canvas-viewport').getBoundingClientRect();"
            "  const s = svg ? svg.getBoundingClientRect() : null;"
            "  const out = {"
            "    fitZoom, userZoom, empty, hasSvg: !!svg, zoom: DGM.state.ui.zoom,"
            "    inside: !!s && s.left >= v.left - 1 && s.top >= v.top - 1"
            "      && s.left + s.width <= v.left + v.width + 1 && s.top + s.height <= v.top + v.height + 1"
            "  };"
            "  await DGM.state.closeDoc(d.id);"
            # 收尾必须把会话复原到断言前的那份文档并等它真的重渲染完：关掉自己建的
            # 文档之后，工具栏/顶栏还停在旧文档上，紧接着的 4d/4e 会读到陈旧的控件
            # （实测：4e 拿到 3 个 pv-opt 而去点一个已经不存在的目标）。
            "  if (prev && DGM.state.doc(prev)) await DGM.state.activateDoc(prev);"
            "  await DGM.preview.render();"
            "  await settle();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"清空后粘贴的自动适应: {fit_clear}")
        try:
            fc = json.loads(fit_clear or "{}")
            if not fc.get("empty"):
                fails.append(f"清空正文后预览应无内容（hasContent 应为 false）：{fit_clear}")
            elif abs(fc.get("userZoom", 0) - fc.get("fitZoom", 0)) < 0.5:
                fails.append(f"探针没能把视口调离适应值，断言不成立：{fit_clear}")
            elif not fc.get("hasSvg"):
                fails.append(f"粘贴的新图没有挂上：#canvas-stage 里没有 svg：{fit_clear}")
            elif abs(fc.get("zoom", 0) - fc.get("userZoom", 0)) < 1e-6 or not fc.get("inside"):
                fails.append(f"清空后粘贴的图没有重新适应视图（沿用了旧图的缩放/位置）：{fit_clear}")
        except Exception as e:
            fails.append(f"清空后粘贴的断言解析失败：{e} / {fit_clear}")

        # ---- 断言 4b3：鹰眼（文本型）全图可见自动隐藏 / 内容出视口显示 / 点击定位 / 开关优先 ----
        # 视觉细节不在这里断言（像素不可靠）；看模块自己的账本 + 真实点击后的 --pan。
        prev_doc = ev("DGM.state.active")
        minimap = ev(
            "(async () => {"
            "  const d = await DGM.state.newDoc('mermaid');"
            "  if (DGM.state.active !== d.id) await DGM.state.activateDoc(d.id);"
            "  const big = ['graph TD'];"
            "  for (let i = 0; i < 30; i++) big.push('  N' + i + '[Node ' + i + '] --> N' + (i + 1) + '[Node ' + (i + 1) + ']');"
            "  await DGM.state.setBodyNow(d.id, big.join('\\n'));"
            "  DGM.editor.loadActive();"
            "  await DGM.preview.render();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const mm = document.getElementById('minimap');"
            "  return JSON.stringify({"
            "    shown: DGM.minimap.debug().shown,"
            "    hidden: mm.hidden,"
            "    shapes: DGM.minimap.debug().shapes,"
            "    btnHidden: document.getElementById('btn-minimap').hidden"
            "  });"
            "})()"
        )
        log(f"鹰眼（文本型·适应整图）: {minimap}")
        mm = {}
        try:
            mm = json.loads(minimap or "{}")
            if int(mm.get("shapes") or 0) <= 0:
                fails.append(f"鹰眼没提取到文本图的轮廓：{minimap}")
            if not mm.get("hidden") or mm.get("shown"):
                fails.append(f"整幅图都在视口里时鹰眼应自动隐藏，实际 {minimap}")
            if mm.get("btnHidden"):
                fails.append(f"有内容时鹰眼开关不应隐藏：{minimap}")
        except Exception as e:
            fails.append(f"鹰眼断言解析失败：{e} / {minimap}")

        zoomed = ev(
            "(async () => {"
            "  for (let i = 0; i < 6; i++) DGM.preview.zoomIn();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const mm = document.getElementById('minimap');"
            "  const r = mm.getBoundingClientRect();"
            "  return JSON.stringify({"
            "    shown: DGM.minimap.debug().shown,"
            "    hidden: mm.hidden,"
            "    rect: { x: r.x, y: r.y, w: r.width, h: r.height },"
            "    pan: document.querySelector('#canvas-stage').style.getPropertyValue('--pan-y')"
            "  });"
            "})()"
        )
        log(f"鹰眼（文本型·放大后）: {zoomed}")
        zm = {}
        try:
            zm = json.loads(zoomed or "{}")
            if not zm.get("shown") or zm.get("hidden"):
                fails.append(f"有元素被推出视口后鹰眼应自动显示，实际 {zoomed}")
            if not zm.get("rect") or zm["rect"]["w"] <= 0:
                fails.append(f"鹰眼显示时没有可点击的矩形：{zoomed}")
        except Exception as e:
            fails.append(f"鹰眼显示断言解析失败：{e} / {zoomed}")

        if zm.get("rect") and zm.get("shown"):
            r = zm["rect"]
            mx = int(r["x"] + r["w"] * 0.5)
            my = int(r["y"] + r["h"] * 0.9)
            cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": mx, "y": my, "button": "left", "clickCount": 1}, timeout=15)
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": mx, "y": my, "button": "left", "clickCount": 1}, timeout=15)
            pan_after = ev("document.querySelector('#canvas-stage').style.getPropertyValue('--pan-y')")
            if pan_after == zm.get("pan"):
                fails.append(f"点击鹰眼没有改变文本视口（--pan-y 仍是 {pan_after}）")
            else:
                log(f"鹰眼点击定位: --pan-y {zm.get('pan')} → {pan_after}")

        fitted = ev(
            "(async () => {"
            "  DGM.preview.fit();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const mm = document.getElementById('minimap');"
            "  return JSON.stringify({ shown: DGM.minimap.debug().shown, hidden: mm.hidden });"
            "})()"
        )
        log(f"鹰眼（文本型·重新适应）: {fitted}")
        try:
            ft = json.loads(fitted or "{}")
            if not ft.get("hidden") or ft.get("shown"):
                fails.append(f"适应视图后全图回到视口内，鹰眼应再次自动隐藏：{fitted}")
        except Exception as e:
            fails.append(f"鹰眼重新隐藏断言解析失败：{e} / {fitted}")

        shrunk = ev(
            "(async () => {"
            "  DGM.preview.fit();"
            "  for (let i = 0; i < 3; i++) DGM.preview.zoomIn();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const midHidden = document.getElementById('minimap').hidden;"
            "  for (let i = 0; i < 3; i++) DGM.preview.zoomOut();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const mm = document.getElementById('minimap');"
            "  return JSON.stringify({ midHidden, shown: DGM.minimap.debug().shown, hidden: mm.hidden });"
            "})()"
        )
        log(f"鹰眼（文本型·放大后再缩小）: {shrunk}")
        try:
            sh = json.loads(shrunk or "{}")
            if sh.get("midHidden"):
                fails.append(f"放大到内容出视口后鹰眼应显示：{shrunk}")
            if not sh.get("hidden") or sh.get("shown"):
                fails.append(f"缩小回全图可见后鹰眼应自动隐藏：{shrunk}")
        except Exception as e:
            fails.append(f"鹰眼缩小断言解析失败：{e} / {shrunk}")

        toggle = ev(
            "(async () => {"
            "  const btn = document.getElementById('btn-minimap');"
            "  const mm = document.getElementById('minimap');"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const off = { pref: DGM.state.settings.editor.minimap, hidden: mm.hidden };"
            "  for (let i = 0; i < 6; i++) DGM.preview.zoomIn();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const offZoomed = { hidden: mm.hidden };"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const on = { pref: DGM.state.settings.editor.minimap, hidden: mm.hidden };"
            "  return JSON.stringify({ off, offZoomed, on });"
            "})()"
        )
        try:
            tgl = json.loads(toggle or "{}")
            if tgl.get("off", {}).get("pref") is not False or not tgl.get("off", {}).get("hidden"):
                fails.append(f"鹰眼开关关闭后没有隐藏/落设置：{toggle}")
            if not tgl.get("offZoomed", {}).get("hidden"):
                fails.append(f"鹰眼开关关闭时应保持隐藏（即使内容出视口）：{toggle}")
            if tgl.get("on", {}).get("pref") is not True or tgl.get("on", {}).get("hidden"):
                fails.append(f"鹰眼开关重新打开后没有在内容出视口时恢复：{toggle}")
        except Exception as e:
            fails.append(f"鹰眼开关断言解析失败：{e} / {toggle}")

        # ---- 断言 4b5：重渲染不得让鹰眼闪动 ----
        # 用户报（2026-12-02）：开着鹰眼改 Mermaid 源码时鹰眼每次重渲染都闪一下。
        # 根因是文本图每次重渲染都走 exitCanvas()，那里无条件 minimap.clear()。
        flicker = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const mm = document.getElementById('minimap');"
            "  const d = DGM.state.activeDoc();"
            "  const body = String(d.body || '');"
            "  const changes = [];"
            "  let prev = mm.hidden;"
            "  const ob = new MutationObserver(() => {"
            "    if (mm.hidden !== prev) { changes.push(mm.hidden); prev = mm.hidden; }"
            "  });"
            "  ob.observe(mm, { attributes: true, attributeFilter: ['hidden'] });"
            "  for (let k = 0; k < 2; k++) {"
            "    await DGM.state.setBodyNow(d.id, body + '\\n  Flicker' + k + '[f' + k + ']');"
            "    DGM.editor.loadActive();"
            "    await DGM.preview.render();"
            "    await wait(500);"
            "  }"
            "  ob.disconnect();"
            "  return JSON.stringify({ changes, hidden: mm.hidden });"
            "})()"
        )
        log(f"鹰眼（重渲染稳定性）: {flicker}")
        try:
            fl = json.loads(flicker or "{}")
            if fl.get("changes"):
                fails.append(f"重渲染时鹰眼发生了隐藏/显示闪动：{flicker}")
            if fl.get("hidden"):
                fails.append(f"内容仍在视口外，重渲染后鹰眼不应隐藏：{flicker}")
        except Exception as e:
            fails.append(f"鹰眼闪动断言解析失败：{e} / {flicker}")

        # 收尾：关掉探针自己建的文档，恢复会话到断言前的那份并等它重渲染完
        ev(
            "(async () => {"
            "  const prev = " + json.dumps(prev_doc) + ";"
            "  const d = DGM.state.activeDoc();"
            "  if (d) await DGM.state.closeDoc(d.id);"
            "  if (prev && DGM.state.doc(prev)) await DGM.state.activateDoc(prev);"
            "  await DGM.preview.render();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  return true;"
            "})()"
        )

        # ---- 断言 4b4：统一图表字号（设置 editor.diagram_font_size）只作用于渲染副本 ----
        font_probe = ev(
            "(async () => {"
            "  const st = DGM.state;"
            "  const old = (st.settings.editor && st.settings.editor.diagram_font_size) || 0;"
            "  const out = { old };"
            "  try {"
            "    await st.patchSettings({ editor: { diagram_font_size: 30 } });"
            "    const m = await st.newDoc('mermaid');"
            "    const body = \"%%{init: {'themeVariables': {'lineColor': '#546678'}}}%%\\nflowchart LR\\n  A[大字体] --> B[统一字号]\";"
            "    await st.setBodyNow(m.id, body);"
            "    DGM.editor.loadActive();"
            "    await DGM.preview.render();"
            "    await new Promise(r => setTimeout(r, 500));"
            "    const msvg = document.querySelector('#canvas-stage svg');"
            "    const mm2 = msvg ? (msvg.outerHTML.match(/font-size:\\s*([0-9.]+)px/) || []) : [];"
            "    out.mermaidFs = mm2[1] ? mm2[1] + 'px' : null;"
            "    out.mermaidBodyClean = !String(st.doc(m.id).body).includes('font-size');"
            "    await st.setFontSize(m.id, 24);"
            "    await DGM.preview.render();"
            "    await new Promise(r => setTimeout(r, 500));"
            "    const msvg2 = document.querySelector('#canvas-stage svg');"
            "    const mm3 = msvg2 ? (msvg2.outerHTML.match(/font-size:\\s*([0-9.]+)px/) || []) : [];"
            "    out.docFs = mm3[1] ? mm3[1] + 'px' : null;"
            "    out.docBodyClean = !String(st.doc(m.id).body).includes('font-size');"
            "    await st.setFontSize(m.id, null);"
            "    await DGM.preview.render();"
            "    await new Promise(r => setTimeout(r, 500));"
            "    const msvg3 = document.querySelector('#canvas-stage svg');"
            "    const mm4 = msvg3 ? (msvg3.outerHTML.match(/font-size:\\s*([0-9.]+)px/) || []) : [];"
            "    out.backFs = mm4[1] ? mm4[1] + 'px' : null;"
            "    await st.closeDoc(m.id);"
            "    const d = await st.newDoc('dot');"
            "    const dot = 'digraph G {\\n  A [label=\"大字体\"];\\n  B [label=\"统一字号\"];\\n  A -> B [label=\"边\"];\\n}';"
            "    await st.setBodyNow(d.id, dot);"
            "    DGM.editor.loadActive();"
            "    await DGM.preview.render();"
            "    await new Promise(r => setTimeout(r, 800));"
            "    const dt = document.querySelector('#canvas-stage svg text');"
            "    out.dotFs = dt ? getComputedStyle(dt).fontSize : null;"
            "    out.dotBodyClean = !String(st.doc(d.id).body).includes('fontsize=30');"
            "    await st.closeDoc(d.id);"
            "  } finally {"
            "    await st.patchSettings({ editor: { diagram_font_size: old } });"
            "  }"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"统一图表字号: {font_probe}")
        try:
            fp = json.loads(font_probe or "{}")
            if fp.get("mermaidFs") != "30px":
                fails.append(f"Mermaid 统一字号没生效（期望 30px）：{font_probe}")
            if fp.get("dotFs") != "30px":
                fails.append(f"DOT 统一字号没生效（期望 30px）：{font_probe}")
            if fp.get("docFs") != "24px":
                fails.append(f"文档级字号没有覆盖全局默认（期望 24px）：{font_probe}")
            if fp.get("backFs") != "30px":
                fails.append(f"清掉文档级字号后没有回到全局默认（期望 30px）：{font_probe}")
            if not fp.get("mermaidBodyClean") or not fp.get("dotBodyClean") or not fp.get("docBodyClean"):
                fails.append(f"统一字号改到了正文（应只影响渲染副本）：{font_probe}")
        except Exception as e:
            fails.append(f"统一字号断言解析失败：{e} / {font_probe}")


        # ---- 断言 4c：ELK 离线包启动预热（3.11.3 起 elk 是 Mermaid 的默认布局） ----
        # 那份 2.4MB ESM 是一次性且常驻的成本（实测 JS 堆 +7.7MB、进程工作集 +16MB、加载约 0.5s）：
        # 以前只在"有依据"时预热，现在每次开 Mermaid 都要用它，所以 boot 里 3 秒后无条件加载。
        elk_warm = ev(
            "(async () => {"
            "  const out = {};"
            "  for (let i = 0; i < 60 && !out.loaded; i++) {"
            "    out.loaded = !!(DGM.preview.elkLoaded && DGM.preview.elkLoaded());"
            "    if (!out.loaded) await new Promise(r => setTimeout(r, 250));"
            "  }"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"ELK 启动预热: {elk_warm}")
        try:
            r = json.loads(elk_warm or "{}")
            if not r.get("loaded"):
                fails.append("启动后没在后台预热 ELK 离线包（main.js 的预热接线断了？）")
        except Exception as e:
            log(f"（断言 4c 解析失败：{e}）")
            fails.append("断言 4c 拿不到结果")

        # ---- 断言 4d：拖拽打开（3.11.3）----
        # mock 里没有原生拖放事件（`ipc.onDragDrop` 返回 null ⇒ `state.ui.fileDrop=false`），
        # 所以直接把 payload 喂给公开的分发函数：验「悬停亮提示层 → 落下开标签页 → 不认的扩展名挡下」。
        drop = ev(
            "(async () => {"
            "  const n0 = DGM.state.docs.length;"
            "  const over = await DGM.shell.handleFileDrop({ type: 'over', paths: ['E:/tmp/probe-drop.dot'], position: { x: 300, y: 300 } });"
            "  const veil = document.querySelector('#drop-veil');"
            "  const veilOn = !!veil && !veil.hidden;"
            "  const dropped = await DGM.shell.handleFileDrop({ type: 'drop', paths: ['E:/tmp/probe-drop.dot'], position: { x: 300, y: 300 } });"
            "  const veilOff = !!veil && veil.hidden;"
            "  const doc = DGM.state.activeDoc() || {};"
            "  const n1 = DGM.state.docs.length;"
            "  const bad = await DGM.shell.handleFileDrop({ type: 'drop', paths: ['E:/tmp/probe-drop.png'], position: { x: 300, y: 300 } });"
            "  const n2 = DGM.state.docs.length;"
            "  if (doc.id) await DGM.state.closeDoc(doc.id);"
            "  return JSON.stringify({ over, veilOn, dropped, veilOff, n0, n1, n2, bad, fmt: doc.format, wired: DGM.state.ui.fileDrop });"
            "})()"
        )
        log(f"拖拽打开: {drop}")
        try:
            r = json.loads(drop or "{}")
            if r.get("wired") is not False:
                fails.append(f"mock 里不该声称接上了原生拖放：{r}")
            if r.get("over") is not False or not r.get("veilOn"):
                fails.append(f"拖入悬停没有亮起提示层：{r}")
            if not r.get("dropped") or r.get("n1") != (r.get("n0") or 0) + 1 or r.get("fmt") != "dot":
                fails.append(f"拖入 .dot 没有开成标签页：{r}")
            if not r.get("veilOff"):
                fails.append(f"落下后提示层没有收起：{r}")
            if r.get("bad") is not False or r.get("n2") != r.get("n1"):
                fails.append(f"拖入 .png 不该开标签页：{r}")
        except Exception as e:
            log(f"（断言 4d 解析失败：{e}）")
            fails.append("断言 4d 拿不到结果")

        # ---- 断言 4e：自动配色的控件与菜单（3.11.4）----
        # mock 只给色系**名单**（id/名字），没有色值 —— 色值真源在 Rust。所以这里验的是
        # "控件出现 / 菜单出得来 / 选中后文档记住 / 展开器缺失时如实报错"，不验颜色。
        pal = ev(
            "(async () => {"
            "  const opts = [...document.querySelectorAll('#pv-opts .pv-opt')];"
            "  const btn = opts.find((b) => /配色|Colors/.test(b.textContent));"
            "  if (!btn) return JSON.stringify({ opts: opts.length, menu: 0 });"
            "  btn.click();"
            "  await new Promise((r) => setTimeout(r, 150));"
            "  const rows = [...document.querySelectorAll('#pop .pop-row')];"
            "  const picks = rows.filter((r) => r.querySelector('.pv-dot') && /松绿|Pine|青瓷|黛蓝|靛青|藕紫|橄榄|赭石|钨灰/.test(r.textContent));"
            "  const target = picks[1] || picks[0];"
            "  const before = (DGM.state.activeDoc() || {}).scheme;"
            "  if (target) target.click();"
            "  await new Promise((r) => setTimeout(r, 500));"
            "  const doc = DGM.state.activeDoc() || {};"
            "  return JSON.stringify({"
            "    opts: opts.length, menu: rows.length, picks: picks.length,"
            "    before: before === undefined ? null : before, after: doc.scheme,"
            "    status: (DGM.state.ui.status || {}).text || '',"
            "  });"
            "})()"
        )
        log(f"自动配色控件: {pal}")
        try:
            r = json.loads(pal or "{}")
            if r.get("menu", 0) < 8:
                fails.append(f"配色菜单没出来或项太少：{r}")
            if r.get("picks", 0) < 6:
                fails.append(f"配色菜单应有 6 个色系：{r}")
            if not r.get("after"):
                fails.append(f"选中色系后文档没有记住（doc.scheme 为空）：{r}")
            if "mock" not in str(r.get("status", "")):
                fails.append(f"mock 下展开器缺失应如实报错，实际状态栏：{r.get('status')!r}")
        except Exception as e:
            log(f"（断言 4e 解析失败：{e}）")
            fails.append("断言 4e 拿不到结果")

        # ---- 断言 5：标签压测 —— 标签过多时 tabbar 必须保持单行 ----
        stress = ev(
            "(async () => {"
            "  for (let i = 0; i < 12; i++) await DGM.state.newDoc(['mermaid','dot','mermaid','dot'][i % 4]);"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const bar = document.querySelector('#tabbar');"
            "  const vm = document.querySelector('#viewmodes');"
            "  const btns = [...vm.querySelectorAll('button')];"
            "  const ys = new Set(btns.map(b => Math.round(b.getBoundingClientRect().top)));"
            "  const tabsYs = new Set([...document.querySelectorAll('#tabs .tab')].map(t => Math.round(t.getBoundingClientRect().top)));"
            "  return JSON.stringify({"
            "    n: document.querySelectorAll('#tabs .tab').length,"
            "    barOver: bar.scrollHeight - bar.clientHeight,"
            "    vmRows: ys.size,"
            "    tabRows: tabsYs.size,"
            "    detail: {"
            "      barH: bar.clientHeight,"
            "      tabsH: document.querySelector('#tabs').offsetHeight,"
            "      addH: document.querySelector('.tab-add') ? document.querySelector('.tab-add').offsetHeight : -1,"
            "      rightH: document.querySelector('.tabbar-right') ? document.querySelector('.tabbar-right').offsetHeight : -1,"
            "      vmH: vm.offsetHeight,"
            "      btnH: btns.length ? btns[0].offsetHeight : -1"
            "    }"
            "  });"
            "})()"
        )
        log(f"标签压测(12 个): {stress}")
        try:
            st = json.loads(stress or "{}")
            if st.get("barOver", 0) > 2:
                fails.append(f"tabbar 内容溢出 {st['barOver']}px（挤成两行）")
            if st.get("vmRows", 1) > 1:
                fails.append(f"viewmodes 变成 {st['vmRows']} 行")
            if st.get("tabRows", 1) > 1:
                fails.append(f"标签条变成 {st['tabRows']} 行")
        except Exception as e:
            log(f"（压测解析失败：{e}）")

        # 诊断：viewmodes 按钮的内部构成
        diag = ev(
            "(() => { const b = document.querySelector('#viewmodes button'); if (!b) return 'none';"
            "  const svg = b.querySelector('svg'), sp = b.querySelector('span');"
            "  const cs = getComputedStyle(b);"
            "  return JSON.stringify({ btnH: b.offsetHeight, btnW: b.offsetWidth,"
            "    lh: cs.lineHeight, fs: cs.fontSize, pad: cs.padding,"
            "    svgH: svg ? svg.getBoundingClientRect().height : -1,"
            "    svgW: svg ? svg.getBoundingClientRect().width : -1,"
            "    spH: sp ? sp.getBoundingClientRect().height : -1,"
            "    spText: sp ? sp.textContent : '' }); })()"
        )
        log(f"viewmodes 按钮构成: {diag}")

        # ---- 断言 5b：转换近入口 + 弹出锚点存活（stopPropagation 约定）----
        # 历史教训：文档级"点外就关"监听会吃掉同一次点击里刚弹出的菜单 ——
        # side-more / tab-more / btn-layout / 状态栏 layout 曾全部死于这个坑
        # （2026-10-13 探针实测：handler 触发、菜单填充、随即被关）。
        # 这里一并守住：修复过的四个锚点 + 新加的两个「转换为」近入口，弹出后必须活着。
        # 顺带钉住「转换为」下拉的**次序**：必须与 `DGM.directions()`（「转换能力一览」
        # 里那张方向清单的同源数据）逐条一致 —— 曾经下拉按 `convert_to` 的声明顺序、
        # 说明页按格式注册表顺序，同一个源看到两套次序。
        anchors = ev(
            "(async () => {"
            "  const out = {};"
            "  const probe = async (name, sel) => {"
            "    const b = document.querySelector(sel);"
            "    if (!b || b.hidden) { out[name] = 'no-anchor'; return; }"
            "    b.click();"
            "    await new Promise(r2 => setTimeout(r2, 0));"
            "    const p = document.querySelector('#pop');"
            "    out[name] = (!p.hidden && p.querySelectorAll('.pop-row').length > 0) ? 'alive' : 'dead';"
            "    document.body.click();"
            "    await new Promise(r2 => setTimeout(r2, 0));"
            "  };"
            # 先切到 Mermaid：只有**有可用目标**的格式才会挂菜单。DOT 只有实验方向
            # （ok=false），点它是进转换对话框 —— 这条路径下面单独断言。
            # 以前这里直接点，等于赌"上一条断言留下的活动文档正好是 Mermaid"。
            "  await DGM.state.newDoc('mermaid');"
            "  await new Promise(r2 => setTimeout(r2, 120));"
            "  await probe('tab-convert', '#tab-convert');"
            "  await probe('side-more', '#side-more');"
            "  await probe('tab-more', '#tab-more');"
            "  await probe('btn-layout', '#btn-layout');"
            "  await probe('status-layout', '#statusbar [data-a=\"layout\"]');"
            "  const f = document.querySelector('#statusbar .st.accent');"
            "  out.statusFormat = f ? (f.tagName + (f.dataset.a ? ':entry' : ':readonly')) : 'missing';"
            # DOT：没有可用目标 ⇒ 不该挂空菜单，而是直接进转换对话框说明原因
            "  await DGM.state.newDoc('dot');"
            "  await new Promise(r2 => setTimeout(r2, 120));"
            "  document.body.click();"
            "  const convBtn = document.querySelector('#tab-convert');"
            "  convBtn.click();"
            "  await new Promise(r2 => setTimeout(r2, 80));"
            "  out.dotConvert = !document.querySelector('#overlay-dialog').hidden ? 'dialog' : 'other';"
            "  try { DGM.dialogs.close(); } catch (e) {}"
            # 下拉次序：逐行比对「转换为 X」与 directions() 的顺序。
            # 这里**固定用 Mermaid 文档**：断言 5b 跑到这时活动文档可能是上一条
            # 断言留下的 DOT（它只有实验方向、没有可用目标），拿它比等于比空集。
            "  const made = await DGM.state.newDoc('mermaid');"
            "  const d = made;"
            "  {"
            "    const fmt = DGM.state.docFmt(d);"
            "    const expect = DGM.directions().filter(c => c.from === fmt.id && c.ok)"
            "      .map(c => DGM.i18n.t('palette.convert', { from: fmt.name, to: DGM.state.fmtById(c.to).name }));"
            "    const b = document.querySelector('#tab-convert');"
            "    if (b && expect.length) {"
            "      b.click();"
            "      await new Promise(r2 => setTimeout(r2, 0));"
            "      out.convOrder = [...document.querySelectorAll('#pop .pop-row .lbl')].map(e => e.textContent.trim());"
            "      out.convOrderExpect = expect;"
            "      document.body.click();"
            "      await new Promise(r2 => setTimeout(r2, 0));"
            "    }"
            "  }"
            "  await DGM.state.closeDoc(made.id);"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"弹出锚点存活: {anchors}")
        try:
            av = json.loads(anchors or "{}")
        except Exception:
            av = {}
        for name in ("tab-convert", "side-more", "tab-more", "btn-layout", "status-layout"):
            if av.get(name) != "alive":
                fails.append(f"弹出锚点 {name} 点击后菜单没存活（点了没反应复现）")
        if av.get("statusFormat") != "SPAN:readonly":
            fails.append(f"状态栏格式项应只读（唯一转换入口是标签条），实际 {av.get('statusFormat')}")
        # DOT 没有可用转换目标：点「转换为」应直接进转换对话框（不挂空菜单）
        if av.get("dotConvert") != "dialog":
            fails.append(f"DOT 的「转换为」应进转换对话框而不是空菜单，实际 {av.get('dotConvert')}")
        if not av.get("convOrderExpect"):
            fails.append("「转换为」下拉没有可验证的目标次序（按钮缺失或当前源没有可用目标）")
        else:
            if av.get("convOrder") != av.get("convOrderExpect"):
                fails.append(
                    "「转换为」下拉的次序与「转换能力一览」不一致："
                    f"{av.get('convOrder')} ≠ {av.get('convOrderExpect')}"
                )

        # ---- 断言 5c：转换对话框切换目标格式不能整屏闪（overlay 不得被隐藏）----
        # 旧实现：点目标 -> close() -> convertTo() 重开，遮罩 hidden 翻两次，用户看到闪屏。
        conv_flash = ev(
            "(async () => {"
            "  const ov = document.getElementById('overlay-dialog');"
            "  const d = await DGM.state.newDoc('mermaid');"
            "  await DGM.dialogs.convertTo();"
            "  const opened = !ov.hidden;"
            "  const hides = [];"
            "  const obs = new MutationObserver(() => { if (ov.hidden) hides.push(1); });"
            "  obs.observe(ov, { attributes: true, attributeFilter: ['hidden'] });"
            "  const tgt = document.querySelector('[data-act=\"sel:dot\"]');"
            "  let clicked = false;"
            "  if (tgt) { tgt.click(); clicked = true; await new Promise(r => setTimeout(r, 300)); }"
            "  obs.disconnect();"
            "  const selected = !!document.querySelector('[data-act=\"sel:dot\"].on');"
            "  const hidden = ov.hidden;"
            "  DGM.dialogs.close();"
            "  await DGM.state.closeDoc(d.id);"
            "  return JSON.stringify({ opened, clicked, hides: hides.length, hidden, selected });"
            "})()"
        )
        log(f"转换目标切换: {conv_flash}")
        try:
            cf = json.loads(conv_flash or "{}")
            if not cf.get("opened"):
                fails.append("转换对话框没打开，无法验证切换目标")
            if not cf.get("clicked"):
                fails.append("转换对话框里找不到 sel:dot 目标按钮")
            if (cf.get("hides") or 0) != 0:
                fails.append(f"切换目标时遮罩被隐藏了 {cf.get('hides')} 次（闪屏）")
            if cf.get("hidden"):
                fails.append("切换目标后转换对话框被关掉了")
            if not cf.get("selected"):
                fails.append("切换目标后 sel:dot 没有选中态")
        except Exception as e:
            fails.append(f"切换目标断言解析失败：{e} / {conv_flash}")

        # ---- 断言 6：侧栏 / AI 面板宽度拖拽（CDP 派发真实鼠标序列）----
        def drag_gutter(gid: str, dx: float, dy: float) -> None:
            ev("document.activeElement && document.activeElement.blur && document.activeElement.blur()")
            hit = ev(
                f"(() => {{ const g = document.querySelector('#{gid}'); const r = g.getBoundingClientRect();"
                f"const x = r.left + r.width / 2, y = r.top + r.height / 2;"
                f"const el = document.elementFromPoint(x, y);"
                f"return (el ? (el.id || el.className) : 'none') + '|' + Math.round(x) + ',' + Math.round(y); }})()"
            )
            pos = ev(
                f"(() => {{ const g = document.querySelector('#{gid}'); "
                f"const r = g.getBoundingClientRect();"
                f"return JSON.stringify([r.left + r.width / 2, r.top + r.height / 2]); }})()"
            )
            x, y = json.loads(pos)
            log(f"    drag {gid}: hit={hit}")
            cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1}, timeout=15)
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x + dx, "y": y + dy, "button": "left"}, timeout=15)
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": x + dx, "y": y + dy, "button": "left", "clickCount": 1}, timeout=15)

        # 拖拽前收掉一切浮层（前面断言可能留着打开的菜单/对话框挡住 mousedown）
        for t in ("keyDown", "keyUp"):
            cdp.call(
                "Input.dispatchKeyEvent",
                {"type": t, "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27},
                timeout=15,
            )
        drain(0.2)

        side0 = ev("document.querySelector('#sidebar').getBoundingClientRect().width")
        ai0 = ev("document.querySelector('#ai-pane').getBoundingClientRect().width")
        drag_gutter("sidebar-gutter", 100, 0)
        drain(0.3)
        side1 = ev("document.querySelector('#sidebar').getBoundingClientRect().width")
        drag_gutter("ai-gutter", -80, 0)
        drain(0.3)
        ai1 = ev("document.querySelector('#ai-pane').getBoundingClientRect().width")
        # 松手后应已落盘到 settings
        saved = ev("JSON.stringify({sw: DGM.state.settings.panels.sidebar_w, aw: DGM.state.settings.panels.ai_w})")
        log(f"侧栏宽 {side0}→{side1} | AI 宽 {ai0}→{ai1} | 已存 {saved}")
        if not (isinstance(side1, (int, float)) and side1 > side0 + 90):
            fails.append(f"侧栏拖宽未生效：{side0}→{side1}")
        if not (isinstance(ai1, (int, float)) and ai1 > ai0 + 70):
            fails.append(f"AI 面板拖宽未生效：{ai0}→{ai1}")

        # 夹取：往死里拖，宽度必须停在边界
        drag_gutter("sidebar-gutter", -600, 0)
        drain(0.3)
        side_min = ev("document.querySelector('#sidebar').getBoundingClientRect().width")
        drag_gutter("ai-gutter", 900, 0)
        drain(0.3)
        ai_min = ev("document.querySelector('#ai-pane').getBoundingClientRect().width")
        log(f"夹取：侧栏→{side_min}（应 180）| AI→{ai_min}（应 260）")
        if side_min != 180:
            fails.append(f"侧栏最小宽度应 180，实际 {side_min}")
        if ai_min != 260:
            fails.append(f"AI 面板最小宽度应 260，实际 {ai_min}")

        # ---- 断言 6.5：AI 的输出块必须**撑满**这一列，且不许溢出（2026-11-07 用户报的） ----
        # 症状一：带长行的代码卡片不跟着面板缩，整栏横向滚动；
        # 症状二：短回复 / 代码卡片只占左边一条，右边空一大片（Markdown 回复却撑满）。
        # 根因都在 `.msg-body` 这一列的宽度策略：子项按 fit-content 定宽、下限是 min-content。
        # 现在两件事各有一条规则（`.msg-body > *{max-width:100%}` + `.msg.bot .msg-body{align-items:stretch}`），
        # 这里在**最小宽度**下用最坏内容一次性验完：不溢出 + 每个块与列同宽。
        ev(
            """document.querySelector('#ai-stream').insertAdjacentHTML('beforeend', `
              <div class="msg bot" id="probe-wide-card"><div class="ava"></div><div class="msg-body">
                <div class="bubble">好的。</div>
                <div class="code-card"><div class="code-card-head"><span class="sp"></span></div>
                <pre>${"x".repeat(400)}</pre></div></div></div>`)"""
        )
        drain(0.2)
        card = ev(
            """(() => {
              const s = document.querySelector('#ai-stream');
              const body = document.querySelector('#probe-wide-card .msg-body');
              const kids = [...body.children];
              return {
                streamOverflow: s.scrollWidth - s.clientWidth,
                col: body.clientWidth,
                widths: kids.map((k) => Math.round(k.getBoundingClientRect().width)),
                names: kids.map((k) => (k.className || "").toString().split(" ")[0]),
                cardOver: kids[kids.length - 1].getBoundingClientRect().width - s.clientWidth,
              };
            })()"""
        )
        log(f"最坏代码卡片 @260px：流溢出 {card and card['streamOverflow']}px / 卡片超出 {card and round(card['cardOver'], 1)}px / 列宽 {card and card['col']} 各块 {card and card['widths']}")
        if not card or card["streamOverflow"] > 1 or card["cardOver"] > 1:
            fails.append("AI 消息里的代码卡片没服从列宽（面板变窄后整栏出现横向滚动）")
        if not card or any(abs(w - card["col"]) > 1 for w in card["widths"]):
            fails.append(f"AI 输出块没撑满列宽：列 {card and card['col']} vs 各块 {card and card['widths']}")
        ev("document.querySelector('#probe-wide-card')?.remove()")

        # ---- 断言 7：源码/预览分隔条拖拽 + 比例落盘 ----
        sp0 = ev("parseFloat(document.querySelector('#split').style.getPropertyValue('--split-src'))")
        drag_gutter("splitter", 120, 0)
        drain(0.3)
        sp1 = ev("parseFloat(document.querySelector('#split').style.getPropertyValue('--split-src'))")
        saved_split = ev("DGM.state.settings.panels.split_src")
        log(f"分隔条比例 {sp0}→{sp1}（拖 +120px）| 落盘 split_src={saved_split}")
        if not (isinstance(sp1, (int, float)) and sp1 > sp0 + 5):
            fails.append(f"分隔条拖拽未生效：{sp0}→{sp1}")

        # ---- 判别实验：合成事件 vs CDP 输入 ----
        synth = ev(
            "(async () => {"
            "  const sp = document.querySelector('#splitter');"
            "  const r = sp.getBoundingClientRect();"
            "  const cx = r.left + r.width / 2, cy = r.top + r.height / 2;"
            "  const at = document.elementFromPoint(cx, cy);"
            "  const mk = (t) => sp.dispatchEvent(new MouseEvent(t, {bubbles: true, cancelable: true, clientX: cx, clientY: cy}));"
            "  mk('mousedown');"
            "  window.dispatchEvent(new MouseEvent('mousemove', {bubbles: true, clientX: cx + 100, clientY: cy}));"
            "  window.dispatchEvent(new MouseEvent('mouseup', {bubbles: true}));"
            "  await new Promise(r2 => setTimeout(r2, 200));"
            "  return JSON.stringify({hit: at ? at.id || at.className : 'none',"
            "    after: document.querySelector('#split').style.getPropertyValue('--split-src')});"
            "})()"
        )
        log(f"合成事件判别: {synth}")

        # ---- 断言 8：二级菜单 —— 从父行内部一路移到子菜单必须全程存活 ----
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}, timeout=15)
        cdp.call("Input.dispatchKeyEvent", {"type": "keyUp", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}, timeout=15)
        drain(0.2)
        mpos = ev("(() => { const b = document.querySelector('#menubar .tb-item'); const r = b.getBoundingClientRect();"
                  "return JSON.stringify([r.left + r.width / 2, r.top + r.height / 2]); })()")
        mx, my = json.loads(mpos)
        cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": mx, "y": my, "button": "left", "clickCount": 1}, timeout=15)
        cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": mx, "y": my, "button": "left", "clickCount": 1}, timeout=15)
        drain(0.3)
        sub = ev(
            "(async () => {"
            "  const row = [...document.querySelectorAll('#pop .pop-row')].find(b => b.querySelector('.arrow-sub'));"
            "  if (!row) return 'no-subrow';"
            "  const r = row.getBoundingClientRect();"
            "  row.dispatchEvent(new MouseEvent('mouseenter', {bubbles: false}));"
            "  await new Promise(r2 => setTimeout(r2, 150));"
            "  const p = document.querySelector('#pop-sub');"
            "  return JSON.stringify({open: !p.hidden, rows: p.querySelectorAll('.pop-row').length,"
            "    rowL: Math.round(r.left), rowR: Math.round(r.right), rowY: Math.round(r.top + r.height / 2),"
            "    subRect: p.hidden ? null : (() => { const s = p.getBoundingClientRect();"
            "      return [Math.round(s.left), Math.round(s.top), Math.round(s.width), Math.round(s.height)]; })()});"
            "})()"
        )
        log(f"二级菜单展开: {sub}")
        try:
            d = json.loads(sub)
        except Exception:
            d = {}
        if isinstance(d, dict) and d.get("open") and d.get("subRect"):
            sx, sy, sw, sh = d["subRect"]
            tx, ty = sx + sw / 2, sy + sh / 2
            # 起点在父行**内部**：真机父/子菜单之间有缝，移动必然跨出 #pop ——
            # 宽限期（220ms）必须在跨越后保住子菜单。移动全程快速连发，不做中途
            # 检查（每步一次 CDP 往返太慢，会把 220ms 宽限拖爆，制造假失败）。
            x0, y0 = float(d["rowL"]) + 10, float(d["rowY"])
            for i in range(1, 15):
                px = x0 + (tx - x0) * i / 14
                py = y0 + (ty - y0) * i / 14
                cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": px, "y": py}, timeout=15)
            alive = ev("!document.querySelector('#pop-sub').hidden")
            log(f"移动到子菜单后存活: {alive}")
            if not alive:
                fails.append("从父菜单移向子菜单途中子菜单消失（宽限期未生效）")

            # 悬停其它行：子菜单**保持**打开（本项目取向：不做行级互斥，避免斜向
            # 移动扫过其它行时误杀 —— 原生菜单用三角形判定，这里用宽限期替代）
            other = ev(
                "(async () => {"
                "  const row = [...document.querySelectorAll('#pop .pop-row')].find(b => !b.querySelector('.arrow-sub'));"
                "  if (!row) return 'none';"
                "  row.dispatchEvent(new MouseEvent('mouseenter', {bubbles: false}));"
                "  await new Promise(r2 => setTimeout(r2, 100));"
                "  return document.querySelector('#pop-sub').hidden ? 'closed' : 'still-open';"
                "})()"
            )
            log(f"悬停其它行: {other}（取向：保持打开）")
            if other != "still-open":
                fails.append(f"悬停其它行后子菜单被误收: {other}")

            # 移到菜单外的空地，宽限到期（220ms）后应收
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": 720, "y": 880}, timeout=15)
            drain(0.5)
            gone = ev("document.querySelector('#pop-sub').hidden")
            log(f"离开菜单 500ms 后收起: {gone}")
            if not gone:
                fails.append("离开菜单家族后子菜单未按时收起")
        elif d.get("open") is False:
            fails.append("悬停带子菜单的行后子菜单没展开")

        # ---- 断言 9：菜单「文件→新建→子菜单」直达创建 —— 不弹对话框、文档 +1 ----
        # 开菜单做幂等处理：tb-item 是点击切换，上一场残留的打开状态会让这一下
        # 变成"关闭" —— 点到菜单里真的有行为止。
        for _ in range(3):
            cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": mx, "y": my, "button": "left", "clickCount": 1}, timeout=15)
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": mx, "y": my, "button": "left", "clickCount": 1}, timeout=15)
            drain(0.25)
            if ev("!!document.querySelector('#pop .pop-row')"):
                break
        # 真实鼠标移到「新建」行上（触发 mouseenter 展开子菜单），再点子菜单第一项
        hover = ev("(() => { const row = [...document.querySelectorAll('#pop .pop-row')].find(b => b.querySelector('.arrow-sub'));"
                   "if (!row) return null; const r = row.getBoundingClientRect();"
                   "return JSON.stringify([r.left + r.width / 2, r.top + r.height / 2]); })()")
        if hover:
            hx, hy = json.loads(hover)
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": hx, "y": hy}, timeout=15)
            drain(0.25)
            # 子菜单的行序 = 注册表顺序（drawio 在最前），而后面几条断言
            # （视口适应 / PNG 导出）验的是**文本文档**；这里按名字挑 Mermaid，
            # 不再"点第一行"——否则注册表一换序，探针就悄悄改成测画布了。
            first_sub = ev("(() => { const rows = [...document.querySelectorAll('#pop-sub .pop-row')];"
                           "const b = rows.find(r => r.textContent.includes('Mermaid')) || rows[0];"
                           "if (!b) return null; const r = b.getBoundingClientRect();"
                           "return JSON.stringify([r.left + r.width / 2, r.top + r.height / 2, b.textContent.trim()]); })()")
            if first_sub:
                fx, fy, flabel = json.loads(first_sub)
                n0 = ev("DGM.state.docs.length")
                cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": fx, "y": fy, "button": "left", "clickCount": 1}, timeout=15)
                cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": fx, "y": fy, "button": "left", "clickCount": 1}, timeout=15)
                drain(0.5)
                n1 = ev("DGM.state.docs.length")
                dlg_hidden = ev("document.querySelector('#overlay-dialog').hidden")
                log(f"菜单直达创建（点「{flabel}」）: 文档 {n0}→{n1} | 对话框未弹: {dlg_hidden}")
                if n1 != n0 + 1:
                    fails.append(f"菜单新建未直达创建：文档 {n0}→{n1}")
                if not dlg_hidden:
                    fails.append("菜单新建仍弹出了新建对话框（重复未消除）")
            else:
                fails.append("子菜单没有可点的行")
        else:
            fails.append("菜单里没有带子菜单的「新建」行")

        # ---- 断言 10：标签栏溢出可用性（滚入视野 / 滚轮横滚 / 渐隐 / Ctrl+Tab）----
        act0 = ev(
            "(async () => {"
            "  await DGM.state.activateDoc(DGM.state.docs[0].id);"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const box = document.querySelector('#tabs');"
            "  const on = box.querySelector('.tab.on');"
            "  const r = on.getBoundingClientRect(), b = box.getBoundingClientRect();"
            "  return JSON.stringify({visible: r.left >= b.left - 2 && r.right <= b.right + 2,"
            "    sl: Math.round(box.scrollLeft), total: DGM.state.docs.length});"
            "})()"
        )
        log(f"激活首标签滚入视野: {act0}")
        try:
            a0 = json.loads(act0)
            if not a0.get("visible"):
                fails.append(f"激活标签未滚入视野: {act0}")
        except Exception as e:
            log(f"（断言 10 解析失败：{e}）")

        tb = ev("(() => { const b = document.querySelector('#tabs').getBoundingClientRect();"
                "return JSON.stringify([b.left + b.width / 2, b.top + b.height / 2]); })()")
        wx, wy = json.loads(tb)
        sl0 = ev("Math.round(document.querySelector('#tabs').scrollLeft)")
        cdp.call("Input.dispatchMouseEvent", {"type": "mouseWheel", "x": wx, "y": wy, "deltaX": 0, "deltaY": 360}, timeout=15)
        drain(0.3)
        sl1 = ev("Math.round(document.querySelector('#tabs').scrollLeft)")
        faded = ev("document.querySelector('#tabs').classList.contains('fade-left')")
        log(f"滚轮横滚: scrollLeft {sl0}→{sl1} | fade-left={faded}")
        if not (isinstance(sl1, (int, float)) and sl1 > sl0):
            fails.append(f"滚轮横滚未生效：{sl0}→{sl1}")
        if not faded:
            fails.append("滚动后左端渐隐未出现")

        act_before = ev("DGM.state.active")
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "modifiers": 2, "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}, timeout=15)
        cdp.call("Input.dispatchKeyEvent", {"type": "keyUp", "modifiers": 2, "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}, timeout=15)
        drain(0.5)
        act_after = ev("DGM.state.active")
        expect_next = ev("(async () => { const i = DGM.state.docs.findIndex(d => d.id === " + json.dumps(act_before) + ");"
                         " return DGM.state.docs[(i + 1) % DGM.state.docs.length].id; })()")
        log(f"Ctrl+Tab 切换: {str(act_before)[:8]}… → {str(act_after)[:8]}…（期望 {str(expect_next)[:8]}…）")
        if act_after != expect_next:
            fails.append("Ctrl+Tab 未按标签顺序循环切换")

        # ---- 断言 10b：Ctrl+K 组合键真的接了线 + 「快捷键总表」内容与实现一致 ----
        # 菜单/总表一直印着 `Ctrl+K Ctrl+T`、`Ctrl+K Ctrl+S`，但 2026-10-25 之前
        # **没有任何实现**（按下去没反应）。这里用真实 CDP 输入钉住两段键，
        # 再把总表的键位格子抓出来，挡住"文档写了、代码没做"的回潮。
        def chord(second: str, code: str, vk: int) -> None:
            for t in ("keyDown", "keyUp"):
                cdp.call("Input.dispatchKeyEvent", {"type": t, "modifiers": 2, "key": "k", "code": "KeyK", "windowsVirtualKeyCode": 75}, timeout=15)
            for t in ("keyDown", "keyUp"):
                cdp.call("Input.dispatchKeyEvent", {"type": t, "modifiers": 2, "key": second, "code": code, "windowsVirtualKeyCode": vk}, timeout=15)
            drain(0.4)

        theme0 = ev("document.documentElement.dataset.theme")
        chord("t", "KeyT", 84)
        theme1 = ev("document.documentElement.dataset.theme")
        log(f"Ctrl+K Ctrl+T: {theme0} → {theme1}（期望切换）")
        if not theme1 or theme1 == theme0:
            fails.append(f"Ctrl+K Ctrl+T 没有切换主题：{theme0} → {theme1}")
        chord("t", "KeyT", 84)  # 切回去，别把主题状态留给后面的截图

        chord("s", "KeyS", 83)
        keys_dlg = ev(
            "JSON.stringify({"
            "  open: !document.querySelector('#overlay-dialog').hidden,"
            "  title: (document.querySelector('#dialog .dialog-head h2') || {}).textContent || '',"
            "  rows: [...document.querySelectorAll('.keys-row .kbd-inline')].map(e => e.textContent.trim())"
            "})"
        )
        log(f"Ctrl+K Ctrl+S: {str(keys_dlg)[:400]}")
        try:
            kd = json.loads(keys_dlg or "{}")
            if not kd.get("open"):
                fails.append("Ctrl+K Ctrl+S 没有打开快捷键窗口")
            if kd.get("title") != "快捷键总表":
                fails.append(f"快捷键窗口标题应为「快捷键总表」，实际 {kd.get('title')!r}")
            rows = kd.get("rows") or []
            for want in ("Ctrl+R", "Ctrl+Tab / Ctrl+Shift+Tab", "Ctrl+Q", "Alt+2", "Ctrl+K Ctrl+T"):
                if want not in rows:
                    fails.append(f"快捷键总表缺少「{want}」（现有：{rows}）")
            if "Alt+1…Alt+5" in rows:
                fails.append("快捷键总表仍在写「Alt+1…Alt+5」——实际只绑了 Alt+1/2/4/5")
            ev("DGM.dialogs.close()")
        except Exception as e:
            fails.append(f"快捷键总表断言解析失败：{e} / {keys_dlg}")

        # Shift+Alt+F：格式化源码。**本探针跑 mock 后端**，格式化器只在 Rust 侧，
        # 所以这里能验的是「快捷键真的接到了 formatSource、失败如实报出来」；
        # 真正的重排由 Rust 单测 + 真机自检（main.js 里的 format_text 断言）覆盖。
        fmt_src = "flowchart TD\nsubgraph S\nA --> B\nend\n"
        fmt_probe = ev(
            "(async () => {"
            "  const d = await DGM.state.newDoc('mermaid');"
            "  await DGM.state.setBodyNow(d.id, " + json.dumps(fmt_src) + ");"
            "  DGM.editor.loadActive();"
            "  document.querySelectorAll('#toasts .toast').forEach(n => n.remove());"
            "  return JSON.stringify({id: d.id, before: DGM.state.doc(d.id).body});"
            "})()"
        )
        for t in ("keyDown", "keyUp"):
            cdp.call("Input.dispatchKeyEvent", {"type": t, "modifiers": 9, "key": "f", "code": "KeyF", "windowsVirtualKeyCode": 70}, timeout=15)
        drain(0.6)
        try:
            fp = json.loads(fmt_probe or "{}")
            after = ev("DGM.state.doc(" + json.dumps(fp.get("id")) + ").body")
            toast = ev("Array.from(document.querySelectorAll('#toasts .toast')).map(n => n.textContent).join('|')")
            log(f"Shift+Alt+F 格式化（mock）: toast={toast!r} body 变为 {after != fp.get('before')}")
            if after != fp.get("before"):
                fails.append(f"mock 后端不该改正文（格式化器在 Rust 侧）：{after!r}")
            if not toast or "格式化失败" not in toast:
                fails.append(f"Shift+Alt+F 没有走到 formatSource（没看到失败提示）：{toast!r}")
            ev("DGM.state.closeDoc(" + json.dumps(fp.get("id")) + ")")
        except Exception as e:
            fails.append(f"格式化快捷键断言解析失败：{e} / {fmt_probe}")


        # ---- 断言 11：侧栏 / AI 面板关闭按钮（togglePanel → body 类）----
        r1 = ev(
            "(async () => {"
            "  document.querySelector('#side-close').click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const off = document.body.classList.contains('no-sidebar');"
            "  document.body.classList.remove('no-sidebar');"  # 复位以便 AI 断言独立观察
            "  return off ? 'closed' : 'not-closed';"
            "})()"
        )
        log(f"侧栏关闭: {r1}")
        if r1 != "closed":
            fails.append("侧栏关闭按钮未生效（no-sidebar 类没挂上）")
        r2 = ev(
            "(async () => {"
            "  document.querySelector('#ai-close').click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const off = document.body.classList.contains('no-ai');"
            "  return off ? 'closed' : 'not-closed';"
            "})()"
        )
        log(f"AI 面板关闭: {r2}")
        if r2 != "closed":
            fails.append("AI 面板关闭按钮未生效（no-ai 类没挂上）")
        # ---- 断言 12：重启还原 —— 重载页面（mock 经 sessionStorage 存活），
        # 关闭过的侧栏必须保持关闭；再打开也要保持打开。----
        cdp.call("Page.reload", {}, timeout=20)
        if not wait_boot():
            fails.append("重载后 30s 内没有 boot 完（DGM 未就绪）")
        restored = ev(
            "JSON.stringify({"
            "  noSidebar: document.body.classList.contains('no-sidebar'),"
            "  noAi: document.body.classList.contains('no-ai'),"
            "  sidebarPref: DGM.state.settings.panels.sidebar,"
            "  aiPref: DGM.state.settings.panels.ai"
            "})"
        )
        log(f"重载后还原: {restored}")
        try:
            rr = json.loads(restored)
            if not rr.get("noSidebar"):
                fails.append("重启后侧栏关闭状态未还原")
            if not rr.get("noAi"):
                fails.append("重启后 AI 面板关闭状态未还原")
        except Exception as e:
            log(f"（断言 12 解析失败：{e}）")
        # 复位给后续断言一个干净状态
        ev(
            "(async () => {"
            "  await DGM.state.patchSettings({ panels: { sidebar: true, ai: true } });"
            "  DGM.shell.render();"
            "})()"
        )
        drain(0.2)

        # ---- 断言 12.1：有图时重新打开 AI 面板，意图滑块必须自动落到「改图」----
        # 2026-10-28 起面板不再有四个页签：一条时间线 + 四档意图滑块（自动/手动覆盖）。
        # 用户报：已经有图时，AI 仍停在上次的「生图」。这里收起再打开，等自动判定落定。
        ai_tab = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  DGM.state.ui.aiIntentOverride = null;"
            "  await DGM.state.patchSettings({ panels: { ai: false } });"
            "  await wait(250);"
            "  document.querySelector('.act.is-ai').click();"
            "  await wait(700);"
            "  document.querySelector('#ai-input').value = '';"
            "  DGM.ai.focus();"
            "  await wait(400);"
            "  const on = document.querySelector('#ai-intent-slider button[data-intent].on');"
            "  const slider = document.querySelector('#ai-intent-slider');"
            "  const auto = document.querySelector('#ai-intent-auto');"
            "  const out = document.querySelector('#ai-out-format');"
            "  const manualBefore = slider && slider.classList.contains('manual');"
            "  const idleHidden = auto.hidden;"
            "  const idleText = auto.textContent.trim();"
            "  document.querySelector('#ai-intent-slider button[data-intent=\"generate\"]').click();"
            "  await wait(120);"
            "  const manualAfter = slider.classList.contains('manual');"
            "  const manualIntent = document.querySelector('#ai-intent-slider button[data-intent].on').dataset.intent;"
            "  const manualHidden = auto.hidden;"
            "  const manualLabel = document.querySelector('#ai-intent-auto-label').textContent.trim();"
            "  if (auto) auto.click();"
            "  await wait(120);"
            "  const autoAfterHidden = auto.hidden;"
            "  /* 判定成功必须显示「自动判定 + 置信度」；失败/未开启必须什么都不显示。 */"
            "  DGM.state.ui.aiIntentOverride = null;"
            "  DGM.state.ui.aiIntentResolved = 'review';"
            "  DGM.state.ui.aiIntentConfidence = 0.86;"
            "  DGM.state.ui.aiIntentFallback = false;"
            "  DGM.bus.emit('settings:changed');"
            "  await wait(50);"
            "  const judgedHidden = auto.hidden;"
            "  const judgedLabel = document.querySelector('#ai-intent-auto-label').textContent.trim();"
            "  const judgedPct = document.querySelector('#ai-intent-conf').textContent.trim();"
            "  DGM.state.ui.aiIntentConfidence = 0;"
            "  DGM.state.ui.aiIntentFallback = true;"
            "  DGM.bus.emit('settings:changed');"
            "  await wait(50);"
            "  return JSON.stringify({"
            "    hasDoc: !!DGM.state.activeDoc(),"
            "    intent: on ? on.dataset.intent : '',"
            "    manualBefore, manualAfter, manualIntent,"
            "    autoAfter: !slider.classList.contains('manual'),"
            "    idleHidden, idleText, manualHidden, manualLabel, autoAfterHidden,"
            "    judgedHidden, judgedLabel, judgedPct,"
            "    hasOut: !!out && out.options.length >= 5,"
            "    visible: !document.body.classList.contains('no-ai')"
            "  });"
            "})()"
        )
        log(f"有图时打开 AI 意图滑块: {ai_tab}")
        try:
            at = json.loads(ai_tab or "{}")
            if not at.get("hasDoc"):
                fails.append("断言 12.1 无依据：当前没有活动文档")
            if not at.get("visible"):
                fails.append("活动栏 AI 按钮没有重新打开面板")
            if at.get("intent") != "review":
                fails.append(f"有图时打开 AI 面板没有自动落到改图：{at.get('intent')}")
            if at.get("manualBefore"):
                fails.append("自动模式下滑块不应处于手动覆盖态")
            if not at.get("idleHidden") or at.get("idleText"):
                fails.append(f"未判定时自动状态必须完全不显示：hidden={at.get('idleHidden')} text={at.get('idleText')!r}")
            if at.get("manualHidden") or at.get("manualLabel") != "回自动":
                fails.append(f"手动覆盖后应显示「回自动」：hidden={at.get('manualHidden')} label={at.get('manualLabel')!r}")
            if not at.get("autoAfterHidden"):
                fails.append("回到自动且未判定时，自动状态应再次隐藏")
            if at.get("judgedHidden") or at.get("judgedLabel") != "自动判定" or at.get("judgedPct") != "86%":
                fails.append(f"判定成功时应显示「自动判定 86%」：hidden={at.get('judgedHidden')} label={at.get('judgedLabel')!r} pct={at.get('judgedPct')!r}")
            if not at.get("manualAfter") or at.get("manualIntent") != "generate":
                fails.append(f"点「生图」没有形成手动覆盖：{at.get('manualAfter')} / {at.get('manualIntent')}")
            if not at.get("autoAfter"):
                fails.append("点「回自动」没有解除手动覆盖")
            if not at.get("hasOut"):
                fails.append("输出格式下拉缺失或选项不足")
        except Exception as e:
            log(f"（断言 12.1 解析失败：{e}）")
            fails.append("断言 12.1 拿不到结果（AI 意图滑块切换可能没接上）")

        # ---- 断言 12.2：搜索并入 Explorer，活动栏不再有搜索/转换中心图标 ----
        search_merge = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const titles = [...document.querySelectorAll('#activitybar .act')].map(b => b.title || '');"
            "  DGM.shell.setSidebarView('explorer'); await wait(250);"
            "  const input = document.querySelector('#side-search-input');"
            "  const hasInput = !!input;"
            "  if (input) {"
            "    input.value = 'graph';"
            "    input.dispatchEvent(new Event('input', { bubbles: true }));"
            "    await wait(900);"
            "  }"
            "  const typed = !!(DGM.state.search.query || '').trim();"
            "  const results = !!document.querySelector('#side-view .search-results');"
            "  const clear = document.querySelector('.explorer-search .search-clear');"
            "  const clearVisible = !!(clear && !clear.hidden);"
            "  if (clear) clear.click();"
            "  await wait(300);"
            "  const restored = !document.querySelector('#side-view .search-results');"
            "  document.dispatchEvent(new KeyboardEvent('keydown', { key: '2', altKey: true, bubbles: true }));"
            "  await wait(300);"
            "  const altFocused = document.activeElement && document.activeElement.id === 'side-search-input';"
            "  DGM.shell.setSidebarView('search'); await wait(250);"
            "  const legacyView = DGM.state.settings.panels.sidebar_view;"
            "  return JSON.stringify({"
            "    hasSearchIcon: titles.some(x => x.includes('搜索')),"
            "    hasConvertIcon: titles.some(x => x.includes('转换中心')),"
            "    hasInput, typed, results, clearVisible, restored, altFocused, legacyView"
            "  });"
            "})()"
        )
        log(f"Explorer 内联搜索: {search_merge}")
        try:
            sm = json.loads(search_merge or "{}")
            if sm.get("hasSearchIcon"):
                fails.append("活动栏仍然有搜索图标（应已并入资源管理器）")
            if sm.get("hasConvertIcon"):
                fails.append("活动栏仍然有转换中心图标（应已移除）")
            if not sm.get("hasInput"):
                fails.append("资源管理器顶部没有搜索框")
            if not sm.get("typed") or not sm.get("results"):
                fails.append(f"在 Explorer 输入查询后没有进入结果态: {search_merge}")
            if not sm.get("clearVisible"):
                fails.append("搜索框有查询时没有清空按钮")
            if not sm.get("restored"):
                fails.append("清空搜索后没有恢复文件树")
            if not sm.get("altFocused"):
                fails.append("Alt+2 没有聚焦 Explorer 搜索框")
            if sm.get("legacyView") != "explorer":
                fails.append(f"旧 sidebar_view=search 没有归一成 explorer：{sm.get('legacyView')}")
        except Exception as e:
            log(f"（断言 12.2 解析失败：{e}）")
            fails.append("断言 12.2 拿不到结果（Explorer 搜索合并可能没接上）")

        # ---- 断言 13：设置窗口左右布局（页签列在左、内容在右）----
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}, timeout=15)
        cdp.call("Input.dispatchKeyEvent", {"type": "keyUp", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}, timeout=15)
        drain(0.2)
        settings_layout = ev(
            "(async () => {"
            "  DGM.dialogs.settings('appearance');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const body = document.querySelector('.dialog-body.has-tabs');"
            "  const tabs = document.querySelector('.dlg-tabs');"
            "  const pane = document.querySelector('.dlg-pane');"
            "  if (!body || !tabs || !pane) return 'missing';"
            "  const cs = getComputedStyle(body);"
            "  const t = tabs.getBoundingClientRect(), pn = pane.getBoundingClientRect();"
            "  const out = { display: cs.display, cols: cs.gridTemplateColumns.split(' ').length,"
            "    tabsLeftOfPane: t.right <= pn.left + 1,"
            "    sameRow: Math.abs(t.top - pn.top) < 4,"
            "    tabW: Math.round(t.width) };"
            "  DGM.dialogs.close();"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"设置窗口布局: {settings_layout}")
        try:
            sl = json.loads(settings_layout)
            if not isinstance(sl, dict) or sl.get("display") != "grid" or not sl.get("tabsLeftOfPane") or not sl.get("sameRow"):
                fails.append(f"设置窗口未左右布局: {settings_layout}")
        except Exception as e:
            log(f"（断言 13 解析失败：{e}）")

        # ---- 断言 13c：桌面版「账户与云端」仍要能填网关地址 ----
        # 网页版那个输入框是死控件（网关恒为同源），已在公开仓按 `ipc.isWeb` 隐藏；
        # 这一条守住"别把桌面版也一起藏了"——桌面要支持自建/内网网关。
        cloud_field = ev(
            "(async () => {"
            "  DGM.dialogs.settings('cloud');"
            "  await new Promise(r => setTimeout(r, 150));"
            "  const out = { hasField: !!document.getElementById('c-baseurl'),"
            "    isWeb: !!(DGM.ipc && DGM.ipc.isWeb) };"
            "  DGM.dialogs.close();"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"桌面版云网关地址输入框: {cloud_field}")
        try:
            cf = json.loads(cloud_field)
            if cf.get("isWeb"):
                fails.append(f"桌面探针不该跑在 web 模式下: {cloud_field}")
            if not cf.get("hasField"):
                fails.append(f"桌面版设置里丢了云网关地址输入框: {cloud_field}")
        except Exception as e:
            log(f"（断言 13c 解析失败：{e}）")

        # ---- 断言 13d：顶栏「使用在线版」：未登录走无票地址，已登录带一次性票据 ----
        # 位置对齐网页版顶栏的「下载客户端」（同一个 .titlebar-actions 首位）；
        # 在线版自己不渲染这个入口（它就是在线的），由 web 构建用 isWeb 关掉。
        online_btn = ev(
            "(async () => {"
            "  const btn = document.getElementById('btn-online');"
            "  if (!btn) return JSON.stringify({missing: true});"
            "  const acts = document.querySelector('.titlebar-actions');"
            # openOnline 用的是模块内的 openExternal（mock 下回落到 window.open），
            # 所以桩要打在 window.open 上，而不是 DGM.cloud.openExternal。
            "  const origWindowOpen = window.open;"
            "  let got = null;"
            "  window.open = (u) => { got = u; return {}; };"
            "  const st = DGM.state.cloud.status || {};"
            # ① 未登录：不回落到带票地址（没有票可换）
            "  DGM.state.cloud.status = { ...st, signed_in: false };"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const fallback = got;"
            # ② 已登录：先换 web 票据，再带 sso 打开（浏览器未登录也能直接进）
            "  DGM.state.cloud.status = { ...st, signed_in: true };"
            "  const origInvoke = DGM.ipc.invoke;"
            "  DGM.ipc.invoke = (cmd, a) => cmd === 'cloud_online_url'"
            "    ? Promise.resolve('https://app.diagramon.com/?lang=zh-CN&sso=probe')"
            "    : origInvoke(cmd, a);"
            "  got = null;"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const ticketed = got;"
            "  DGM.ipc.invoke = origInvoke;"
            "  DGM.state.cloud.status = st;"
            "  window.open = origWindowOpen;"
            "  return JSON.stringify({first: acts.firstElementChild === btn,"
            "    label: btn.textContent.trim(), title: btn.title || '',"
            "    fallback, ticketed, isWeb: !!(DGM.ipc && DGM.ipc.isWeb)});"
            "})()"
        )
        log(f"顶栏使用在线版: {online_btn}")
        try:
            ob = json.loads(online_btn)
            if ob.get("missing"):
                fails.append("顶栏缺「使用在线版」入口")
            else:
                if not ob.get("first"):
                    fails.append(f"「使用在线版」不在标题栏动作区第一位（网页版「下载客户端」的位置）: {online_btn}")
                if not ob.get("label") or not ob.get("title"):
                    fails.append(f"「使用在线版」没有文案/提示: {online_btn}")
                fb = ob.get("fallback") or ""
                if not fb.startswith("https://app.diagramon.com/?lang="):
                    fails.append(f"未登录点「使用在线版」没有打开在线版地址: {online_btn}")
                if "sso=" in fb:
                    fails.append(f"未登录不该带票: {online_btn}")
                tk = ob.get("ticketed") or ""
                if "sso=probe" not in tk:
                    fails.append(f"已登录点「使用在线版」没有换票据: {online_btn}")
        except Exception as e:
            log(f"（断言 13d 解析失败：{e}）")

        # ---- 断言 13b：帮助 →「转换能力一览」的注册表表格不用横向滚动就能看全 ----
        # 该页从设置「格式与转换」与侧栏转换中心合并而来；设置里不应再有这个只读页。
        settings_width = ev(
            "(async () => {"
            "  DGM.dialogs.settings('appearance');"
            "  await new Promise(r => setTimeout(r, 120));"
            "  const tabLabels = [...document.querySelectorAll('.dlg-tabs .dlg-tab')].map(b => b.textContent.trim());"
            "  DGM.dialogs.close();"
            "  DGM.dialogs.convertReference();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const dlg = document.querySelector('#dialog');"
            "  const wrap = document.querySelector('.reg-wrap');"
            "  const tbl = document.querySelector('.reg-table');"
            "  if (!wrap || !tbl) return 'missing';"
            "  const out = {"
            "    dialogW: Math.round(dlg.getBoundingClientRect().width),"
            "    wrapW: wrap.clientWidth, tableW: Math.round(tbl.getBoundingClientRect().width),"
            "    overflowX: wrap.scrollWidth > wrap.clientWidth + 1,"
            "    hasSettingsConvertTab: tabLabels.some(x => x.includes('格式与转换')),"
            "    hasAction: !!dlg.querySelector('[data-act^=conv]') || !!dlg.querySelector('.conv-card button')"
            "  };"
            "  DGM.dialogs.close();"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"帮助 → 转换能力一览: {settings_width}")
        try:
            sw = json.loads(settings_width)
            if sw == "missing":
                fails.append("帮助 →「转换能力一览」没渲染出注册表表格")
            elif sw.get("overflowX"):
                fails.append(
                    f"转换能力一览的表格仍要横向滚动（表 {sw.get('tableW')}px / 容器 {sw.get('wrapW')}px，"
                    f"窗口 {sw.get('dialogW')}px）"
                )
            if sw.get("hasSettingsConvertTab"):
                fails.append("设置窗口里仍然有「格式与转换」页")
            if sw.get("hasAction"):
                fails.append("转换能力一览里出现了操作按钮（应只读）")
        except Exception as e:
            log(f"（断言 13b 解析失败：{e}）")

        # ---- 断言 14：账户入口存在且**独立**，并且不在菜单里 ----
        # 只查结构（这里还没登录，点下去会弹登录窗口 —— 那是断言 15 的事；
        # "切到账户视图"要等登录之后，见断言 16）。
        acct_check = ev(
            "(() => {"
            "  const labels = [...document.querySelectorAll('#menubar .tb-item')].map(b => b.textContent.trim());"
            "  const inMenu = labels.some(x => x.includes('账户'));"
            "  const acts = [...document.querySelectorAll('#activitybar .act')];"
            "  const act = acts.find(b => b.title.trim() === '账户');"
            "  const cloudBtn = acts.find(b => b.title.includes('云端文档'));"
            "  return JSON.stringify({inMenu, noBtn: !act, distinct: !!cloudBtn && cloudBtn !== act});"
            "})()"
        )
        log(f"账户入口: {acct_check}")
        try:
            ac = json.loads(acct_check)
            if ac.get("inMenu"):
                fails.append("菜单里仍有「账户」顶级项")
            if ac.get("noBtn"):
                fails.append("活动栏没有账户按钮（title 应为「账户」）")
            if not ac.get("distinct"):
                fails.append("账户与云端文档共用了同一个活动栏按钮")
        except Exception as e:
            log(f"（断言 14 解析失败：{e}）")

        # ---- 断言 14b：帮助菜单下有三种格式的官方文档入口（Mermaid / DOT / D2）----
        # 这三条点了会用系统浏览器打开官方文档（不是"离线优先不外跳"的占位）。D2 是后加的，
        # 这里钉住它别在后续调整菜单时被漏掉。**只读标签，不点那三行** ——
        # 点了会真去开浏览器，探针不该做这种副作用。
        doc_menu = ev(
            "(() => {"
            "  const bar = document.querySelector('#menubar .tb-item[data-menu=\"help\"]');"
            "  if (!bar) return JSON.stringify({err: 'no-help-item'});"
            "  bar.click();"
            "  const rows = [...document.querySelectorAll('#pop .pop-row .lbl')].map(e => e.textContent.trim());"
            "  bar.click();"
            "  const has = (s) => rows.some(x => x.includes(s));"
            "  return JSON.stringify({rows, mermaid: rows.includes('Mermaid 文档'), dot: rows.includes('Graphviz DOT 文档'),"
            "    d2: rows.includes('D2 文档'), ref: has('转换能力一览'),"
            "    refRow: rows.find(x => x.includes('转换能力一览')) || '', ro: has('只读')});"
            "})()"
        )
        log(f"帮助菜单文档入口: {doc_menu}")
        try:
            dm = json.loads(doc_menu or "{}")
            if dm.get("err"):
                fails.append(f"找不到帮助菜单：{dm.get('err')}")
            else:
                for key, name in (("mermaid", "Mermaid 文档"), ("dot", "Graphviz DOT 文档"), ("d2", "D2 文档")):
                    if not dm.get(key):
                        fails.append(f"帮助菜单缺「{name}」入口（现有：{dm.get('rows')}）")
                if not dm.get("ref"):
                    fails.append(f"帮助菜单缺「转换能力一览」入口（现有：{dm.get('rows')}）")
                if dm.get("ro"):
                    fails.append(f"帮助菜单「转换能力一览」仍带「只读」字样：{dm.get('refRow')!r}")
        except Exception as e:
            fails.append(f"帮助菜单文档入口断言解析失败：{e} / {doc_menu}")

        # ---- 断言 15：未登录时点「账户」→ 直接弹登录窗口；注册地址可复制且由配置推导 ----
        # 三件事一起验：登录搬进了独立窗口（不再内联在侧栏）、窗口只做登录（注册是跳官网的
        # 导航动作）、回显的注册地址来自 settings.cloud.base_url 而不是硬编码域名。
        login_check = ev(
            "(async () => {"
            "  const act = [...document.querySelectorAll('#activitybar .act')]"
            "    .find(b => b.title.trim() === '账户');"
            "  if (!act) return JSON.stringify({noact: true});"
            "  const before = DGM.state.settings.panels.sidebar_view;"
            "  act.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const ov = document.getElementById('overlay-dialog');"
            "  const dlg = document.getElementById('dialog');"
            "  const open = !!ov && ov.hidden === false;"
            "  const link = dlg.querySelector('[data-act=register]');"
            "  const box = dlg.querySelector('#lg-url-input');"
            "  const inline = !!dlg.querySelector('#lg-email');"
            "  const after = DGM.state.settings.panels.sidebar_view;"
            "  if (link) link.click();"
            "  await new Promise(r => setTimeout(r, 150));"
            "  const url = box ? box.value : '';"
            "  const base = (DGM.state.settings.cloud || {}).base_url || '';"
            "  const ro = box ? box.readOnly : false;"
            "  if (DGM.dialogs) DGM.dialogs.close();"
            "  return JSON.stringify({open, hasLink: !!link, hasBox: !!box, ro, url, base,"
            "    inline, before, after, title: (dlg.querySelector('h2') || {}).textContent || ''});"
            "})()"
        )
        log(f"登录窗口: {login_check}")
        try:
            lc = json.loads(login_check)
            if lc.get("noact"):
                fails.append("活动栏没有账户按钮")
            else:
                if not lc.get("open"):
                    fails.append("未登录点「账户」没有弹出登录窗口")
                if not lc.get("inline"):
                    fails.append("登录窗口里没有邮箱输入框")
                if not lc.get("hasLink"):
                    fails.append("登录窗口没有「去官网注册」链接")
                if not lc.get("hasBox") or not lc.get("ro"):
                    fails.append("注册地址不是可复制的只读输入框")
                want = (lc.get("base") or "").rstrip("/") + "/register"
                if lc.get("url") != want:
                    fails.append(f"注册地址未由配置推导：{lc.get('url')} != {want}")
                if lc.get("before") != lc.get("after"):
                    fails.append(f"未登录点「账户」不该切视图：{lc.get('before')} -> {lc.get('after')}")
        except Exception as e:
            log(f"（断言 15 解析失败：{e}）")

        # ---- 断言 16：登录后「云端文档」是目录树；「保存到云端」开的是树形选目录窗口 ----
        # 顺带守住"登录状态只有一份"：登录是从 DGM.state.cloudLogin 做的（等价于在
        # 任意一处登录），云端文档视图必须立刻是"已登录"的样子，而不需要再登录一次。
        cloud_ui = ev(
            "(async () => {"
            "  await DGM.state.cloudLogin('probe+free@example.com', 'secret');"
            "  DGM.shell.setSidebarView('cloud');"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const rows = document.querySelectorAll('#side-view .ct-row').length;"
            "  const folders = document.querySelectorAll('#side-view .ct-row .fld').length;"
            "  const docs = document.querySelectorAll('#side-view .ct-row .sz').length;"
            # 云端文档视图**不该**有存储用量：额度归「账户」视图（同一份服务端数据）。
            # 这里两个都查：新的 .ct-foot 和老式的 progress 都不允许出现。
            "  const quotaStrip = !!document.querySelector('#side-view .ct-foot');"
            "  const quotaProgress = document.querySelectorAll('#side-view progress').length;"
            "  const signIn = !!document.querySelector('#side-view [data-a=login]');"
            "  const err = DGM.state.cloud.lastError || '';"
            "  await DGM.cloud.saveDoc();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const dlg = document.getElementById('dialog');"
            "  const picks = dlg.querySelectorAll('.pk-tree [data-pick]').length;"
            "  const name = (dlg.querySelector('#cs-name') || {}).value || '';"
            "  const canCreate = !!dlg.querySelector('#cs-new-folder');"
            "  if (DGM.dialogs) DGM.dialogs.close();"
            "  await new Promise(r => setTimeout(r, 100));"
            "  const act = [...document.querySelectorAll('#activitybar .act')]"
            "    .find(b => b.title.trim() === '账户');"
            "  if (act) act.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const view = DGM.state.settings.panels.sidebar_view;"
            "  const card = !!document.querySelector('#side-view .acct-card');"
            "  const quota = !!document.querySelector('#side-view .acct-quota');"
            # AI 权益：mock 登录后是免费套餐（enabled=false）→ 必须出现「未开通」徽标；
            # 而"服务端没给这个字段"（ai=null）要走"—"未知，两者不能混。
            "  const aiBadge = document.querySelector('#side-view .acct-badge');"
            "  const aiOff = !!document.querySelector('#side-view .acct-ai-off');"
            # 免费套餐没有额度可看 → 不该有第二条进度条（存储那条仍在）
            "  const quotaBars = document.querySelectorAll('#side-view .acct-quota').length;"
            "  return JSON.stringify({rows, folders, docs, quotaStrip, quotaProgress, signIn, err,"
            "    picks, name, canCreate, view, card, quota, aiBadge: !!aiBadge,"
            "    aiText: aiBadge ? aiBadge.textContent.trim() : '', aiOff, quotaBars});"
            "})()"
        )
        log(f"云端文档树 / 保存窗口: {cloud_ui}")
        try:
            cu = json.loads(cloud_ui)
            if cu.get("err"):
                fails.append(f"云端报错：{cu.get('err')}")
            if not cu.get("rows") or not cu.get("folders"):
                fails.append(f"云端文档视图没有渲染目录树: {cloud_ui}")
            if cu.get("docs", 0) < 1:
                fails.append("云端目录树里没有文档行（只列了目录）")
            if cu.get("signIn"):
                fails.append("已登录后云端文档视图仍在要求登录（登录状态不统一）")
            if cu.get("quotaStrip") or cu.get("quotaProgress"):
                fails.append(f"云端文档视图不该显示存储用量（额度在「账户」视图）: {cloud_ui}")
            if (cu.get("picks") or 0) < 2:
                fails.append(f"保存到云端窗口没有目录选择树: {cloud_ui}")
            if not cu.get("name"):
                fails.append("保存到云端窗口没有预填文档名")
            if not cu.get("canCreate"):
                fails.append("保存到云端窗口缺少「新建子目录」入口")
            # 已登录 → 点「账户」应当**切视图**（而不是再弹登录窗口）
            if cu.get("view") != "account":
                fails.append(f"已登录点「账户」未切到账户视图: {cu.get('view')}")
            if not cu.get("card"):
                fails.append("账户视图没有账户卡片")
            if not cu.get("quota"):
                fails.append("账户视图没有配额块（额度必须在这里能看到）")
            if not cu.get("aiBadge"):
                fails.append("账户视图没有 AI 权益徽标（套餐里的 AI 服务状态）")
            if not cu.get("aiOff"):
                fails.append(f"免费套餐的 AI 权益应显示为「未开通」: {cu.get('aiText')}")
        except Exception as e:
            log(f"（断言 16 解析失败：{e}）")

        # ---- 断言 13e：后端错误在英文界面被翻译（ERR_RULES / errText） ----
        # Rust 侧错误仍是中文字面量；en-US 下由前端规则表翻译，翻不了就保留原文（不吞信息）。
        err_i18n = ev(
            "(() => {"
            "  const zh0 = DGM.i18n.lang;"
            "  DGM.i18n.setLang('en-US', { persist: false });"
            "  const out = {"
            "    doc: DGM.i18n.errText('文档不存在：untitled-3'),"
            "    big: DGM.i18n.errText('文件太大（12 MiB，上限 8 MiB），不像是图表文件'),"
            "    cloud: DGM.i18n.errText('云网关 409：version conflict'),"
            "    unknown: DGM.i18n.errText('某条未登记的后端错误'),"
            "  };"
            "  DGM.i18n.setLang(zh0, { persist: false });"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"后端错误本地化: {err_i18n}")
        try:
            ei = json.loads(err_i18n)
            if "Document not found" not in (ei.get("doc") or ""):
                fails.append(f"英文界面没翻译「文档不存在」: {ei.get('doc')}")
            if "File is too large" not in (ei.get("big") or ""):
                fails.append(f"英文界面没翻译「文件太大」: {ei.get('big')}")
            if "Cloud gateway 409" not in (ei.get("cloud") or ""):
                fails.append(f"英文界面没翻译云网关错误: {ei.get('cloud')}")
            if ei.get("unknown") != "某条未登记的后端错误":
                fails.append(f"未登记的错误不该被吞掉: {ei.get('unknown')}")
        except Exception as e:
            log(f"（断言 13e 解析失败：{e}）")

        # ---- 断言 16c：账户页动作按网页版布局（刷新进卡片、退出登录下沉页脚 + 二次确认） ----
        acct_acts = ev(
            "(async () => {"
            "  DGM.shell.setSidebarView('account');"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const view = document.getElementById('side-view');"
            "  const card = view.querySelector('.acct-card');"
            "  const out = view.querySelector('.acct-foot .acct-out');"
            "  const legacy = view.querySelector('.side-acts [data-a=\"refresh\"], .side-acts [data-a=\"out\"]');"
            "  const refresh = card ? card.querySelector('.acct-refresh') : null;"
            "  if (!out) return JSON.stringify({missing: true});"
            "  const use = out.querySelector('use');"
            "  const outIcon = use ? use.getAttribute('href') : '';"
            # 颜色必须是客户端 ghost 的常规文字色（不是网页版的危险红）：
            # 造一个同 class 的按钮做对照，避免把主题变量写死进断言。
            "  const probe = document.createElement('button');"
            "  probe.className = 'btn ghost sm';"
            "  document.body.appendChild(probe);"
            "  const sameColor = getComputedStyle(probe).color === getComputedStyle(out).color;"
            "  probe.remove();"
            "  out.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const confirmOpen = !!(document.querySelector('#dialog .dialog-body .callout.warn'));"
            "  const noBtn = document.querySelector('#dialog [data-act=\"no\"]');"
            "  if (noBtn) noBtn.click();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  return JSON.stringify({refresh: !!refresh, out: !!out, legacyActs: !!legacy,"
            "    confirmOpen, stillSigned: !!DGM.state.cloud.status.signed_in, outIcon, sameColor});"
            "})()"
        )
        log(f"账户页动作布局: {acct_acts}")
        try:
            aa = json.loads(acct_acts)
            if aa.get("missing"):
                fails.append("账户页缺「退出登录」页脚按钮")
            else:
                if not aa.get("refresh"):
                    fails.append(f"账户卡右上角没有刷新图标: {acct_acts}")
                if aa.get("legacyActs"):
                    fails.append(f"账户页不该再有旧的按钮组（刷新/退出应各归其位）: {acct_acts}")
                if not aa.get("confirmOpen"):
                    fails.append(f"点「退出登录」没有二次确认: {acct_acts}")
                if not aa.get("stillSigned"):
                    fails.append(f"取消二次确认后不该退出登录: {acct_acts}")
                if aa.get("outIcon") != "#i-logout":
                    fails.append(f"「退出登录」没用与网页版同一个出口图标: {acct_acts}")
                if aa.get("sameColor") is not True:
                    fails.append(f"「退出登录」文字色应与 ghost 常规色一致（不用网页版的危险红）: {acct_acts}")
        except Exception as e:
            log(f"（断言 16c 解析失败：{e}）")

        # ---- 断言 16d：账户页「用户后台」→ 换一次性票据后用系统浏览器打开控制台 ----
        console_btn = ev(
            "(async () => {"
            "  const view = document.getElementById('side-view');"
            "  const btn = view.querySelector('[data-a=\"console\"]');"
            "  if (!btn) return JSON.stringify({missing: true});"
            "  const origInvoke = DGM.ipc.invoke;"
            "  const origWindowOpen = window.open;"
            "  let asked = null, opened = null;"
            "  DGM.ipc.invoke = (cmd, a) => {"
            "    if (cmd === 'cloud_console_url') { asked = cmd; return Promise.resolve('https://www.diagramon.com/sso?ticket=probe'); }"
            "    return origInvoke(cmd, a);"
            "  };"
            "  window.open = (u) => { opened = u; return {}; };"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  DGM.ipc.invoke = origInvoke;"
            "  window.open = origWindowOpen;"
            "  return JSON.stringify({asked, opened, label: btn.textContent.trim()});"
            "})()"
        )
        log(f"用户后台入口: {console_btn}")
        try:
            cb = json.loads(console_btn)
            if cb.get("missing"):
                fails.append("账户页缺「用户后台」按钮")
            else:
                if cb.get("asked") != "cloud_console_url":
                    fails.append(f"点用户后台没有先换票据: {console_btn}")
                if not (cb.get("opened") or "").startswith("https://www.diagramon.com/sso?ticket="):
                    fails.append(f"用户后台没有交给系统浏览器打开: {console_btn}")
        except Exception as e:
            log(f"（断言 16d 解析失败：{e}）")

        # ---- 断言 16b：点云端文档 → 标签页用云端名字，切走再切回也不会变「未命名」 ----
        # 2026-11-14 报的问题：打开云端文件后标签页变成「未命名-N.ext」。两个成因一起守：
        #   ① doc_mark_cloud 返回的 Doc（后端生成的 untitled 名）把前端设好的名字盖掉；
        #   ② 名字只存在前端对象上，任何 Session 形响应（doc_activate）整组替换 state.docs 后丢失。
        cloud_open = ev(
            "(async () => {"
            "  DGM.shell.setSidebarView('cloud');"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const row = [...document.querySelectorAll('#side-view .ct-row')]"
            "    .find(x => x.querySelector('.sz') && x.textContent.includes('登录流程.mmd'));"
            "  if (!row) return JSON.stringify({err: 'cloud-row-missing'});"
            "  row.click();"
            "  await new Promise(r => setTimeout(r, 500));"
            "  const d = DGM.state.activeDoc();"
            "  if (!d) return JSON.stringify({err: 'no-active-doc'});"
            "  const opened = { name: d.name, kind: d.kind };"
            "  const id = d.id;"
            # 再点一次同一行：必须只切回已有标签页，不能再开一个（2026-11-15 报的问题）
            "  const docsBefore = DGM.state.docs.length;"
            "  const row2 = [...document.querySelectorAll('#side-view .ct-row')]"
            "    .find(x => x.querySelector('.sz') && x.textContent.includes('登录流程.mmd'));"
            "  if (!row2) return JSON.stringify({err: 'cloud-row-missing-2'});"
            "  row2.click();"
            "  await new Promise(r => setTimeout(r, 400));"
            "  const dup = { before: docsBefore, after: DGM.state.docs.length, active: DGM.state.active };"
            "  await DGM.state.activateDoc('d1');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  await DGM.state.activateDoc(id);"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const again = DGM.state.doc(id);"
            "  const tab = [...document.querySelectorAll('#tabs .tab .nm')].map(n => n.textContent.trim());"
            "  await DGM.state.closeDoc(id);"
            "  await DGM.state.activateDoc('d1');"
            # 切回原文档时编辑器也要跟着换回来（activateDoc 不管编辑器；
            # 否则后面「Tab 光标处插入」那条断言读到的还是云端文档的正文）
            "  if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();"
            "  if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  return JSON.stringify({opened, after: again && { name: again.name, kind: again.kind }, tab, dup, id});"
            "})()"
        )
        log(f"云端文档打开后的标签名: {cloud_open}")
        try:
            co = json.loads(cloud_open)
            if co.get("err"):
                fails.append(f"云端文档没打开: {co.get('err')}")
            if (co.get("opened") or {}).get("name") != "登录流程.mmd":
                fails.append(f"打开云端文档后名字不对（应为 登录流程.mmd）: {co.get('opened')}")
            if (co.get("opened") or {}).get("kind") != "cloud":
                fails.append(f"云端文档应以 kind=cloud 打开: {co.get('opened')}")
            if (co.get("after") or {}).get("name") != "登录流程.mmd":
                fails.append(
                    f"切走再切回后名字变回未命名（Session 形响应抹掉了名字）: {co.get('after')}"
                )
            if "登录流程.mmd" not in (co.get("tab") or []):
                fails.append(f"标签条里没有云端文档名: {co.get('tab')}")
            dup = co.get("dup") or {}
            if dup.get("after") != dup.get("before"):
                fails.append(f"重复点击同一份云端文档又开了一个标签页: {dup}")
            if dup.get("active") != co.get("id"):
                fails.append(f"重复点击同一份云端文档没有切回原标签页: {dup}")
        except Exception as e:
            log(f"（断言 16b 解析失败：{e}）")

        # ---- 断言 16e：共享对话（已登录 + 云端文档）→ 创建链接 / 复制可用 ----
        share_dlg = ev(
            "(async () => {"
            "  DGM.shell.setSidebarView('cloud');"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const row = [...document.querySelectorAll('#side-view .ct-row')]"
            "    .find(x => x.querySelector('.sz') && x.textContent.includes('登录流程.mmd'));"
            "  if (!row) return JSON.stringify({err: 'cloud-row-missing'});"
            "  row.click();"
            "  await new Promise(r => setTimeout(r, 500));"
            "  const doc = DGM.state.activeDoc();"
            "  if (!doc) return JSON.stringify({err: 'no-doc'});"
            "  const cloudId = doc.cloudId;"
            "  document.getElementById('tab-share').click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const dlg = document.getElementById('dialog');"
            "  const title = (dlg.querySelector('h2') || {}).textContent || '';"
            "  const create = dlg.querySelector('[data-act=\"create\"]');"
            "  if (!create) return JSON.stringify({err: 'no-create', title});"
            "  create.click();"
            "  await new Promise(r => setTimeout(r, 600));"
            "  const url = (document.getElementById('share-url') || {}).value || '';"
            "  const copy = !!document.querySelector('[data-act=\"copy\"]');"
            "  const marked = !!(DGM.share && DGM.share.isActive(cloudId));"
            "  const close = document.getElementById('dialog').querySelector('[data-close]');"
            "  if (close) close.click();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  await DGM.state.closeDoc(doc.id);"
            "  await DGM.state.activateDoc('d1');"
            "  if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();"
            "  if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  return JSON.stringify({title, url, copy, marked});"
            "})()"
        )
        log(f"共享对话: {share_dlg}")
        try:
            sd = json.loads(share_dlg)
            if sd.get("err"):
                fails.append(f"共享对话没走通: {sd}")
            else:
                if sd.get("title") != "共享这份图":
                    fails.append(f"共享窗口标题不对: {sd.get('title')}")
                if not (sd.get("url") or "").startswith("https://app.diagramon.com/s/"):
                    fails.append(f"创建分享后没有链接: {sd}")
                if not sd.get("copy"):
                    fails.append(f"分享链接窗口缺复制按钮: {sd}")
                if not sd.get("marked"):
                    fails.append(f"创建后标签条共享按钮没有点亮: {sd}")
        except Exception as e:
            log(f"（断言 16e 解析失败：{e}）")

        # ---- 断言 17：有 AI 权益时，账户视图要给出真实额度（信用点，不是 ¥） ----
        # mock 里换一份带 enabled=true 的账户快照（等价于会员套餐），
        # 验证：AI 行变「已开通」+ 出现第二条额度块 + 剩余与周期都写出来。
        ai_credit = ev(
            "(() => {"
            "  DGM.state.cloud.status.account = Object.assign({}, DGM.state.cloud.status.account, {"
            "    plan_name: '会员',"
            "    ai: { enabled: true, credit_monthly_micros: 20000000, credit_used_micros: 3200000,"
            "          period_start: '2026-10-01T00:00:00+00:00', period_end: '2026-11-01T00:00:00+00:00' } });"
            "  DGM.shell.setSidebarView('account');"
            "  return 1;"
            "})()"
        )
        # setSidebarView 走 patchSettings（异步），等一帧再读 DOM
        ev("(async () => { await new Promise(r => setTimeout(r, 300)); return 1; })()")
        ai_view = ev(
            "(() => {"
            "  const boxes = [...document.querySelectorAll('#side-view .acct-quota')];"
            "  const on = document.querySelector('#side-view .acct-ai-on');"
            "  const aiBox = boxes.find(b => /AI/.test(b.querySelector('h5').textContent));"
            "  const txt = aiBox ? aiBox.textContent.replace(/\\s+/g, ' ').trim() : '';"
            "  return JSON.stringify({on: !!on, boxes: boxes.length, txt});"
            "})()"
        )
        log(f"AI 额度块: {ai_view}")
        try:
            av = json.loads(ai_view)
            if not av.get("on"):
                fails.append(f"AI 已开通时没显示「已开通」: {ai_view}")
            if (av.get("boxes") or 0) < 2:
                fails.append("AI 已开通时账户视图应有两条额度块（存储 + AI）")
            txt = av.get("txt") or ""
            if "3.2" not in txt or "20" not in txt:
                fails.append(f"AI 额度没显示已用/总额（3.2 / 20 信用点）: {txt}")
            if "剩余 16.8" not in txt:
                fails.append(f"AI 额度没显示剩余（应为 16.8 信用点）: {txt}")
            if "¥" in txt or "元" in txt:
                fails.append(f"AI 额度单位不该用货币符号（服务端是信用点）: {txt}")
        except Exception as e:
            log(f"（断言 17 解析失败：{e}）")

        # ---- 断言 18：从活动栏「账户」登录 → 登录完**落到账户视图**，且按钮不会卡在旧状态 ----
        # 用户实测路径：未登录 → 侧栏停在「资源浏览器」→ 点「账户」→ 在登录窗口里登录
        # ⇒ 只弹一句「已登录」，账户侧栏不出现；**换过别的侧栏面板再点又能用了**。
        # 两个成因一起守（去掉任一个这条都会红）：
        #   ① 登录只是中途一站 —— 入口要把"登录完接着做什么"传进去（openLogin.onSuccess）
        #   ② 活动栏不能拿 render 时的快照判 signed —— 登录/登出不会重渲染它
        #      （`cloud:changed` 原本只喂侧栏），快照会让按钮永远停在"未登录"那一支上
        acct_login = ev(
            "(async () => {"
            "  await DGM.state.cloudLogout();"
            "  DGM.shell.setSidebarView('explorer');"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const pick = () => [...document.querySelectorAll('#activitybar .act')]"
            "    .find(b => b.title.trim() === '账户');"
            "  const act = pick();"
            "  if (!act) return JSON.stringify({noact: true});"
            "  act.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const ov = document.getElementById('overlay-dialog');"
            "  const dialogOpen = !!ov && ov.hidden === false;"
            "  const viewBefore = DGM.state.settings.panels.sidebar_view;"
            "  const em = document.getElementById('lg-email');"
            "  const pw = document.getElementById('lg-pass');"
            "  if (em) em.value = 'probe@example.com';"
            "  if (pw) pw.value = 'secret';"
            "  const ok = document.getElementById('lg-ok');"
            "  if (ok) ok.click();"
            "  await new Promise(r => setTimeout(r, 600));"
            "  const viewAfter = DGM.state.settings.panels.sidebar_view;"
            "  const sidebarOn = !!DGM.state.settings.panels.sidebar;"
            "  const card = !!document.querySelector('#side-view .acct-card');"
            "  const stillOpen = !!ov && ov.hidden === false;"
            # 再点一次：应当走"已登录"分支（当前视图就是账户 → 收起侧栏），
            # 而不是又弹登录窗口、也不该毫无反应 —— 后两者都是活动栏停在旧快照的症状
            "  const act2 = pick();"
            "  if (act2) act2.click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const sidebarAfter2nd = !!DGM.state.settings.panels.sidebar;"
            "  const dlgAfter2nd = !!ov && ov.hidden === false;"
            "  const viewAfter2nd = DGM.state.settings.panels.sidebar_view;"
            # 复原到"已登录 + 账户视图"，后面的截图要拍这个现场
            "  DGM.shell.setSidebarView('account');"
            "  await new Promise(r => setTimeout(r, 300));"
            "  return JSON.stringify({dialogOpen, viewBefore, viewAfter, sidebarOn, card,"
            "    stillOpen, sidebarAfter2nd, dlgAfter2nd, viewAfter2nd});"
            "})()"
        )
        log(f"账户登录续做: {acct_login}")
        try:
            al = json.loads(acct_login)
            if al.get("noact"):
                fails.append("活动栏没有账户按钮")
            else:
                if not al.get("dialogOpen"):
                    fails.append("未登录点「账户」没弹登录窗口")
                if al.get("viewBefore") != "explorer":
                    fails.append(f"前置状态不对（点之前应停在 explorer）: {al.get('viewBefore')}")
                if al.get("stillOpen"):
                    fails.append("登录成功后登录窗口没关掉")
                if al.get("viewAfter") != "account":
                    fails.append(f"从「账户」登录成功后应落到账户视图: {al.get('viewAfter')}")
                if not al.get("sidebarOn"):
                    fails.append("登录成功后侧栏没打开")
                if not al.get("card"):
                    fails.append("登录成功后账户视图没有账户卡片")
                if al.get("dlgAfter2nd"):
                    fails.append("已登录后再点「账户」又弹了登录窗口（活动栏没跟着刷新）")
                if al.get("sidebarAfter2nd") or al.get("viewAfter2nd") != "account":
                    fails.append(f"已登录后再点「账户」没走「当前视图就收起」这一支（按钮停在旧快照上）: {acct_login}")
        except Exception as e:
            log(f"（断言 18 解析失败：{e}）")

        # ---- 断言 19：「保存到云端」未登录时先去登录，登录完**接着把这次保存做完** ----
        # 同一类问题的第二个入口：登录是中途一站，回来不该把用户丢在门口。
        save_resume = ev(
            "(async () => {"
            "  await DGM.state.cloudLogout();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  await DGM.cloud.saveDoc();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const ov = document.getElementById('overlay-dialog');"
            "  const loginOpen = !!ov && ov.hidden === false;"
            "  const loginBox = !!document.getElementById('lg-email');"
            "  const saveBox1 = !!document.getElementById('cs-name');"
            "  const em = document.getElementById('lg-email');"
            "  const pw = document.getElementById('lg-pass');"
            "  if (em) em.value = 'probe@example.com';"
            "  if (pw) pw.value = 'secret';"
            "  const ok = document.getElementById('lg-ok');"
            "  if (ok) ok.click();"
            "  await new Promise(r => setTimeout(r, 800));"
            "  const saveBox2 = !!document.getElementById('cs-name');"
            "  const saveOpen = !!ov && ov.hidden === false;"
            "  if (DGM.dialogs) DGM.dialogs.close();"
            "  await new Promise(r => setTimeout(r, 120));"
            "  return JSON.stringify({loginOpen, loginBox, saveBox1, saveBox2, saveOpen});"
            "})()"
        )
        log(f"保存续做: {save_resume}")
        try:
            sr = json.loads(save_resume)
            if not (sr.get("loginOpen") and sr.get("loginBox")):
                fails.append(f"未登录点「保存到云端」没先去登录: {save_resume}")
            if sr.get("saveBox1"):
                fails.append(f"未登录时不该直接开保存窗口: {save_resume}")
            if not sr.get("saveBox2"):
                fails.append(f"登录成功后没接着打开保存窗口（这次保存没续做）: {save_resume}")
        except Exception as e:
            log(f"（断言 19 解析失败：{e}）")

        # ---- 断言 20：云网关模型 —— 登录后有、分组显示、默认自动选中、登出后清空 ----
        # 这条对应"登录了但 AI 面板还说没有模型"的观感问题（用户 2026-10-11 反馈），
        # 以及用户拍板的两条：**分组显示**、**登录后自动选第一个网关模型为默认**。
        # 四个环节一起守，缺一个都会红：
        #   ① 未登录 → 网关模型恒为 0（靠它守住"登出必须清空"）
        #   ② 登录（有权益）→ 出现网关模型，且默认被指到第一个
        #   ③ AI 面板下拉要有分组小标题（菜单栏那个独立「AI」菜单已移除，2026-11-08）
        #   ④ 登出 → 清空，且默认不再指向网关别名
        gw = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const out = {};"
            "  await DGM.state.cloudLogout(); await wait(250);"
            "  out.outGw = DGM.state.gatewayModels().length;"
            "  out.outLocal = DGM.state.modelChoices().filter(m => String(m.group).indexOf('provider:') === 0).length;"
            "  await DGM.state.cloudLogin('probe@example.com', 'secret'); await wait(400);"
            "  out.inGw = DGM.state.gatewayModels().map(m => m.id);"
            "  out.inDefault = DGM.state.ai().default_model;"
            "  out.current = (DGM.state.currentModel() || {}).id || '';"
            "  const aiBtn = [...document.querySelectorAll('#activitybar .act')]"
            "    .find(b => b.title.indexOf(DGM.i18n.t('mi.aiPanel')) === 0);"
            "  if (!DGM.state.panels().ai && aiBtn) { aiBtn.click(); await wait(250); }"
            "  const mdl = document.querySelector('#ai-model');"
            "  if (mdl) { mdl.click(); await wait(200); }"
            "  out.labels = [...document.querySelectorAll('#pop .pop-label')].map(e => e.textContent.trim());"
            "  out.rows = [...document.querySelectorAll('#pop .pop-row .lbl')].map(e => e.textContent.trim());"
            "  const onRow = document.querySelector('#pop .pop-row.on .lbl');"
            "  out.checked = onRow ? onRow.textContent.trim() : '';"
            "  if (DGM.pop) DGM.pop.hide();"
            "  await DGM.state.cloudLogout(); await wait(300);"
            "  out.afterLogoutGw = DGM.state.gatewayModels().length;"
            "  out.afterLogoutDefault = DGM.state.ai().default_model;"
            "  out.afterLogoutIsGw = DGM.state.isGatewayModel(DGM.state.ai().default_model);"
            # 复原成"会员已登录 + AI 面板可见"，后面的截图要拍这个现场
            "  await DGM.state.cloudLogin('probe@example.com', 'secret'); await wait(400);"
            "  if (!DGM.state.panels().ai && aiBtn) { aiBtn.click(); await wait(250); }"
            "  const m2 = document.querySelector('#ai-model');"
            "  if (m2) { m2.click(); await wait(200); }"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"云网关模型: {gw}")
        try:
            g = json.loads(gw)
            if g.get("outGw") != 0:
                fails.append(f"未登录时网关模型应为空: {g.get('outGw')}")
            if (g.get("outLocal") or 0) < 1:
                fails.append(f"本地 BYOK 模型不该被云状态影响: {g.get('outLocal')}")
            if g.get("inGw") != ["glm-5.2", "qwen3-max"]:
                fails.append(f"登录后没拿到网关模型别名: {g.get('inGw')}")
            if g.get("inDefault") != "gw:glm-5.2":
                fails.append(f"登录后没自动选中第一个网关模型: {g.get('inDefault')}")
            if g.get("current") != "gw:glm-5.2":
                fails.append(f"当前模型没落到网关别名上: {g.get('current')}")
            want_groups = ["Diagramon 云网关", "OpenAI", "Ollama (local)"]
            if g.get("labels") != want_groups:
                fails.append(f"AI 面板下拉没有两组小标题（应为 {want_groups}）: {g.get('labels')}")
            rows = g.get("rows") or []
            if not rows or "GLM-5.2" not in rows[0]:
                fails.append(f"下拉里网关组没排在最前: {rows}")
            if not any("gpt-4o" in r for r in rows):
                fails.append(f"下拉里没有本地那组: {rows}")
            if "GLM-5.2" not in (g.get("checked") or ""):
                fails.append(f"下拉没把网关默认模型标成选中: {g.get('checked')}")
            if g.get("afterLogoutGw") != 0:
                fails.append(f"登出后网关模型没清空: {g.get('afterLogoutGw')}")
            if g.get("afterLogoutIsGw"):
                fails.append(f"登出后默认模型仍指向网关别名: {g.get('afterLogoutDefault')}")
        except Exception as e:
            log(f"（断言 20 解析失败：{e}）")

        # ---- 断言 20b：菜单结构（2026-11-08 用户拍板）----
        #   ① 顶级菜单里没有独立的「AI」（命令仍在命令面板 / AI 面板里可用）；
        #   ②「设置…」挂在**编辑**菜单末尾（原先在视图菜单）；
        #   ③ 帮助菜单：应用内帮助 → 格式文档 → 应用自身（更新 / 官网 / 关于），「关于」压尾。
        menu = ev(
            "(() => {"
            "  const bar = [...document.querySelectorAll('#menubar .tb-item')];"
            "  const rows = (id) => {"
            "    const b = bar.find(x => x.dataset.menu === id);"
            "    if (!b) return null;"
            "    b.click();"
            "    const r = [...document.querySelectorAll('#pop .pop-row .lbl')].map(e => e.textContent.trim());"
            "    b.click();"
            "    return r;"
            "  };"
            "  const T = (k) => DGM.i18n.t(k);"
            "  return JSON.stringify({"
            "    tops: bar.map(b => b.dataset.menu),"
            "    edit: rows('edit'), help: rows('help'),"
            "    tSettings: T('mi.appearance'), tWebsite: T('mi.website'), tAbout: T('mi.about'),"
            "    tGuide: T('mi.guide'), tKeys: T('mi.shortcuts'), tConv: T('mi.convertRef'), tUpd: T('mi.checkUpdate'),"
            "  });"
            "})()"
        )
        log(f"菜单结构: {menu}")
        try:
            m = json.loads(menu)
            if "ai" in (m.get("tops") or []):
                fails.append(f"顶级菜单里还有独立的 AI 菜单: {m.get('tops')}")
            if (m.get("edit") or [None])[-1] != m.get("tSettings"):
                fails.append(f"「设置…」没挂到编辑菜单末尾: {m.get('edit')}")
            want_help = [m.get("tGuide"), m.get("tKeys"), m.get("tConv")]
            got_help = m.get("help") or []
            if got_help[:3] != want_help:
                fails.append(f"帮助菜单开头不是「使用指南 / 快捷键 / 转换能力」: {got_help[:3]}")
            if got_help[-3:] != [m.get("tUpd"), m.get("tWebsite"), m.get("tAbout")]:
                fails.append(f"帮助菜单尾部不是「检查更新 / 官网 / 关于」: {got_help[-3:]}")
            if m.get("tAbout") != "关于":
                fails.append(f"「关于」这一项应就是「关于」（不再带产品名）: {m.get('tAbout')}")
        except Exception as e:
            log(f"（断言 20b 解析失败：{e}）")

        # ---- 断言 21：保存对话框按**本标签页的格式**推荐扩展名 ----
        # 历史 bug 形态（v2 客户端踩过，见其 FileService.SaveFileAsync 的注释）：类型清单按注册表
        # 顺序排、Mermaid 恒在第一 ⇒ drawio / DOT / Excalidraw 标签页另存为时被补成 `.mmd`，
        # 后缀与内容对不上、下次打开按错格式解析。这里钉住三件事：
        #   1) 建议文件名带本格式的规范扩展名；
        #   2) 类型清单第一项是本格式、首扩展名即规范扩展名（Win32 拿它当缺省后缀），末项是「所有文件」；
        #   3) 用户把名字里的后缀删掉时，落盘路径补回**本格式**的扩展名。
        save_check = ev(
            "(async () => {"
            "  const seen = []; let ret = null;"
            "  const orig = DGM.ipc.dialog.pickSavePath;"
            "  DGM.ipc.dialog.pickSavePath = async (o) => { seen.push(JSON.parse(JSON.stringify(o || {}))); return ret; };"
            "  const got = [];"
            "  for (const fmt of ['mermaid', 'dot', 'd2', 'drawio', 'excalidraw', 'plantuml']) {"
            "    const d = await DGM.state.newDoc(fmt);"
            "    await DGM.state.activateDoc(d.id);"
            "    ret = null; await DGM.shell.saveActive(true);"
            "    const o = seen[seen.length - 1] || {};"
            "    ret = 'E:/tmp/probe-' + fmt; await DGM.shell.saveActive(true);"
            "    const after = DGM.state.doc(d.id) || {};"
            "    got.push({ fmt, def: o.defaultPath || '', filters: o.filters || [], saved: after.path || '' });"
            "  }"
            "  DGM.ipc.dialog.pickSavePath = orig;"
            "  return JSON.stringify(got);"
            "})()"
        )
        log(f"保存扩展名推荐: {save_check}")
        try:
            CANON = {"mermaid": "mmd", "dot": "dot", "d2": "d2", "drawio": "drawio", "excalidraw": "excalidraw", "plantuml": "puml"}
            rows = json.loads(save_check or "[]")
            if len(rows) != len(CANON):
                fails.append(f"保存扩展名推荐没跑全（拿到 {len(rows)} 个格式）")
            for row in rows:
                fmt = row.get("fmt")
                ext = CANON.get(fmt)
                if not ext:
                    continue
                if not str(row.get("def") or "").lower().endswith("." + ext):
                    fails.append(f"{fmt} 标签页的建议文件名没带规范扩展名 .{ext}：{row.get('def')}")
                filters = row.get("filters") or []
                if not filters:
                    fails.append(f"{fmt} 保存对话框没有文件类型清单（用户删掉后缀就会存出个没后缀的文件）")
                    continue
                if (filters[0].get("extensions") or [None])[0] != ext:
                    fails.append(f"{fmt} 类型清单第一项不是本格式的规范扩展名（Win32 据此补后缀）：{filters[0]}")
                if "*" not in (filters[-1].get("extensions") or []):
                    fails.append(f"{fmt} 类型清单末项不是「所有文件」：{filters[-1]}")
                if not str(row.get("saved") or "").lower().endswith("." + ext):
                    fails.append(f"{fmt} 用户没写后缀时应补 .{ext}，实际落盘路径 {row.get('saved')}")
        except Exception as e:
            fails.append(f"保存扩展名推荐断言解析失败：{e} / {save_check}")

        # ================= 断言 C-L1~C-L3：画布生命周期回归（C2） =================
        # 目标：把 v3.8.12/.13 连修两次的同一根因（画布「就绪状态」被误重置 → 旧载荷
        # 串到下一次转换）变成自动断言。三条路径对齐架构方案 C2：
        #   C-L1 连续转换两次：对同一正文 A 转画布 → 换正文 B 再转 → 画布必须是 B（A 不残留）
        #   C-L2 两个画布标签来回切：drawio 与 excalidraw 各一份，来回切 → 各自画布内容对得上、不互串
        #   C-L3 关闭标签后残留载荷：teardown 后 host 实例清理干净、无挂起载荷，再开同格式不继承旧 payload
        #
        # 驱动方式：直接用 DGM.canvas 的公开 API（show / teardown / isReady / loadedDoc），
        # 配合上面 serve_ui 的协议桩（真实承载页接口 __apply / __hostQueue 的确定性替身）。
        # 断言读桩里 `window.__lastLoad`（最后一次收到的载荷）+ `__actions` 序列，
        # 以及 DGM.canvas 的内部状态，正撞「第二次载入卡在 pending」原 bug。
        canvas_lc = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            # 条件等待：固定 `wait(150)` 在本机 headless 下不够 —— canvas 的宿主队列靠
            # `setInterval(120ms)` 轮询分发，而 headless 的计时器会被节流到 ~1s/次；
            # 桩的 `ready` 又是 iframe 解析后 20ms 才发。于是"show 之后 150ms 看
            # `__lastLoad`"会稳定地看到空串，把"还没轮到"误判成"载荷丢了"。
            # 改成等到条件成立（或超时）再看：快机器立刻通过，慢机器不会被冤。
            "  const until = async (fn, ms = 3000) => {"
            "    const t0 = performance.now();"
            "    while (!fn()) { if (performance.now() - t0 > ms) break; await wait(50); }"
            "    return fn();"
            "  };"
            "  const out = {};"
            "  const cv = DGM.canvas;"
            "  const stubOf = (fmt) => {"
            "    const e = document.querySelector('#canvas-host iframe.canvas-' + fmt);"
            "    return e ? e.contentWindow : null;"
            "  };"
            "  const loadOf = (fmt) => (stubOf(fmt) ? (stubOf(fmt).__lastLoad || '') : '');"
            # 先清掉可能残留的画布实例，从干净状态开始
            "  for (const f of ['drawio','excalidraw']) { if (cv.supports(f)) cv.teardown(f); }"
            "  await until(() => !document.querySelector('#canvas-host iframe.canvas-drawio') &&"
            "                      !document.querySelector('#canvas-host iframe.canvas-excalidraw'));"
            "  cv.init({ container: document.getElementById('canvas-host') });"
            #
            "  const dA = await DGM.state.newDoc('drawio');"
            "  DGM.state.setBody(dA.id, 'A_MARKER_PROBE');"
            "  const dB = await DGM.state.newDoc('drawio');"
            "  DGM.state.setBody(dB.id, 'B_MARKER_PROBE');"
            "  const dX = await DGM.state.newDoc('excalidraw');"
            "  DGM.state.setBody(dX.id, '{}');"
            #
            # ---- C-L1 连续转换两次（次次都是新的一版，旧的不得残留）----
            "  cv.show(dA); await until(() => loadOf('drawio').includes('A_MARKER_PROBE'));"
            "  out.lc1_first = loadOf('drawio');"
            "  cv.show(dB); await until(() => loadOf('drawio').includes('B_MARKER_PROBE'));"
            "  out.lc1_second = loadOf('drawio');"
            #
            # ---- C-L2 两个画布标签来回切（格式甲/格式乙，各认各的）----
            "  const beforeSwitchDrawio = loadOf('drawio');"
            "  cv.show(dX); await until(() => loadOf('excalidraw'));"              # 切到 excalidraw
            "  out.lc2_ex = loadOf('excalidraw');"
            "  out.lc2_drawioUnchanged = loadOf('drawio') === beforeSwitchDrawio;"
            "  cv.show(dA); await until(() => loadOf('drawio').includes('A_MARKER_PROBE'));"  # 切回 drawio
            "  out.lc2_drawioBack = loadOf('drawio');"
            #
            # ---- C-L3 关闭标签后残留载荷（teardown 清理 + 重开不继承旧 payload）----
            "  cv.teardown('drawio');"
            "  await until(() => !document.querySelector('#canvas-host iframe.canvas-drawio'));"
            "  out.lc3_gone = !!document.querySelector('#canvas-host iframe.canvas-drawio');"
            "  out.lc3_loaded = cv.loadedDoc('drawio');"
            "  out.lc3_ready = cv.isReady('drawio');"
            "  const dC = await DGM.state.newDoc('drawio');"
            "  DGM.state.setBody(dC.id, 'C_MARKER_PROBE');"
            "  cv.show(dC); await until(() => loadOf('drawio').includes('C_MARKER_PROBE'));"
            "  out.lc3_reopen = loadOf('drawio');"
            # 诊断：为什么桩没收到载荷（iframe 在不在 / __apply 有没有 / 动作序列空了没）
            "  const dbgF = document.querySelector('#canvas-host iframe.canvas-drawio');"
            "  out.lc_dbg = {"
            "    supportsDrawio: cv.supports('drawio'),"
            "    drawioFrame: !!dbgF,"
            "    frameCount: document.querySelectorAll('#canvas-host iframe').length,"
            "    applyType: dbgF ? typeof dbgF.contentWindow.__apply : 'no-frame',"
            "    actions: dbgF ? (dbgF.contentWindow.__actions || []).length : -1,"
            "    lastAction: dbgF && dbgF.contentWindow.__actions && dbgF.contentWindow.__actions.length"
            "      ? JSON.stringify(dbgF.contentWindow.__actions[dbgF.contentWindow.__actions.length - 1]) : ''"
            "  };"
            # ---- C-L4 代际过滤：上一份文档的迟到事件不得写进新文档（审计 2026-11-03 M-27）----
            #  真实场景：`__hostQueue` 里躺着 A 的 autosave，用户已切到 B，120ms 后才被 drain；
            #  或 drawio 的 1.5s autosave 去抖在换图之后才到期。两者都会把 A 的正文写进 B。
            #  这里用桩的 `__pushRaw` 按指定代际注入，确定性地复现。
            "  const dE = await DGM.state.newDoc('drawio');"
            "  DGM.state.setBody(dE.id, 'E_BODY');"
            "  const dF = await DGM.state.newDoc('drawio');"
            "  DGM.state.setBody(dF.id, 'F_BODY');"
            # 这一段**全部同步**：代际 bump、队列排空都是同步的，只有承载页回 ack 要等。
            # 以前靠 `until()` 等 120ms 轮询，headless 的计时器被节流后断言就变成
            # "轮询有没有轮到"——同一份代码单跑全绿、门禁里偶发红（实测三次）。
            # 现在用 `cv.drainNow()` 直接排空，判定只剩代码逻辑。
            "  cv.show(dE);"
            "  const epochE = cv.epoch('drawio');"
            "  out.lc4_showBumped = epochE >= 1;"
            "  cv.drainNow('drawio');"
            "  const staleBefore = cv.staleDropped();"
            # ① 正控：**当前代际**的 autosave 必须落进 E（同步排空后立刻读）
            "  stubOf('drawio').__pushRaw({ event: 'autosave', xml: 'E_LIVE_EDIT' }, epochE);"
            "  cv.drainNow('drawio');"
            "  out.lc4_currentApplied = DGM.state.doc(dE.id).body;"
            # ② 切到 F：代际 bump 是同步的，直接比（不等 ack）
            "  cv.show(dF);"
            "  out.lc4_epochBumped = cv.epoch('drawio') === epochE + 1;"
            "  cv.drainNow('drawio');"
            # ③ 旧代际的 autosave（模拟上一份文档的迟到事件）必须被丢弃、不得写进 F
            "  stubOf('drawio').__pushRaw({ event: 'autosave', xml: 'STALE_FROM_E' }, epochE);"
            "  cv.drainNow('drawio');"
            "  out.lc4_staleBody = DGM.state.doc(dF.id).body;"
            "  out.lc4_staleNotApplied = DGM.state.doc(dF.id).body !== 'STALE_FROM_E';"
            "  out.lc4_staleDropped = cv.staleDropped() - staleBefore;"
            # ④ F 自己那一代际的 autosave 仍然要生效（别把正常路径一起掐死）
            "  stubOf('drawio').__pushRaw({ event: 'autosave', xml: 'F_LIVE_EDIT' }, cv.epoch('drawio'));"
            "  cv.drainNow('drawio');"
            "  out.lc4_freshApplied = DGM.state.doc(dF.id).body;"
            # ⑤ 没有代际信息（旧承载页 / 代际 0）的事件照旧放行 —— 前后兼容
            "  stubOf('drawio').__pushRaw({ event: 'autosave', xml: 'LEGACY_NO_EPOCH' }, 0);"
            "  cv.drainNow('drawio');"
            "  out.lc4_legacyApplied = DGM.state.doc(dF.id).body;"
            # ⑥ 承载页最终要收到新代际（这条只能等 ack，但换文档后一定会有）
            "  out.lc4_handshake = await until("
            "    () => stubOf('drawio').__hostEpoch === cv.epoch('drawio'),"
            "    15000,"
            "  );"
            # 诊断：失败时不要只看到"断言红了"，把内部状态一起带出来
            # （epoch / 承载页收到没 / 两条队列长度 / 兜底次数）。
            "  const w = stubOf('drawio');"
            "  out.lc4_dbg = {"
            "    epochE,"
            "    epochNow: cv.epoch('drawio'),"
            "    hostEpoch: w ? w.__hostEpoch : 'no-frame',"
            "    hasEpochs: w ? Array.isArray(w.__hostEpochs) : null,"
            "    qLen: w ? w.__hostQueue.length : -1,"
            "    eLen: w && w.__hostEpochs ? w.__hostEpochs.length : -1,"
            "    staleDropped: cv.staleDropped(),"
            "    ackFallbacks: cv.ackFallbacks(),"
            "    loadedDoc: cv.loadedDoc('drawio'),"
            "    dE: dE.id, dF: dF.id,"
            "  };"
            # 复原：清掉画布实例，别影响后面的截图/断言
            "  for (const f of ['drawio','excalidraw']) cv.teardown(f);"
            "  return JSON.stringify(out);"
            "})()",
            # 这个块内部自己要等：代际握手 up to 15s、换文档 ack up to 15s、
            # 三个"事件是否落地"各 up to 8s ⇒ 默认 20s 必然不够（实测报成
            # `CDP 等回包超时`，看着像浏览器挂了，其实是预算不够）。
            120,
        )
        log(f"画布生命周期（C2）: {canvas_lc}")
        try:
            cl = json.loads(canvas_lc or "{}")
        except Exception:
            cl = {}
        # C-L1：第二次 show 后桩里必须是 B，而不是还停在 A —— 这正是"旧载荷串到下次"的判别式
        if not str(cl.get("lc1_first", "")).find("A_MARKER_PROBE") >= 0:
            fails.append(f"画布第一次载入没收到 A：{cl.get('lc1_first')!r}")
        if not str(cl.get("lc1_second", "")).find("B_MARKER_PROBE") >= 0:
            fails.append(f"画布第二次载入没收到 B（旧 A 残留 / 卡在 pending）：{cl.get('lc1_second')!r}")
        if str(cl.get("lc1_second", "")).find("A_MARKER_PROBE") >= 0:
            fails.append(f"画布第二次载入仍带着 A 的载荷（就绪状态被误重置）：{cl.get('lc1_second')!r}")
        # C-L2：excalidraw 收自己的场景（它的正文 '{}'），drawio 切走再切回内容不变、不串
        if not str(cl.get("lc2_ex", "")):
            fails.append(f"excalidraw 画布没有收到任何载荷：{cl.get('lc2_ex')!r}")
        if "A_MARKER_PROBE" in str(cl.get("lc2_ex", "")) or "B_MARKER_PROBE" in str(cl.get("lc2_ex", "")):
            fails.append(f"excalidraw 画布串进了 drawio 的载荷：{cl.get('lc2_ex')!r}")
        if cl.get("lc2_drawioUnchanged") is not True:
            fails.append(f"切到 excalidraw 时 drawio 画布内容被改了（串图）：{cl.get('lc2_drawioUnchanged')}")
        if not str(cl.get("lc2_drawioBack", "")).find("A_MARKER_PROBE") >= 0:
            fails.append(f"切回 drawio 后画布不是 A：{cl.get('lc2_drawioBack')!r}")
        # C-L3：teardown 后实例清理干净，重开不继承旧 payload
        if cl.get("lc3_gone") is not False:
            fails.append("关闭标签后 drawio 承载 iframe 还在（teardown 没删实例）")
        if cl.get("lc3_loaded") is not None:
            fails.append(f"关闭标签后 loadedDoc 没清：{cl.get('lc3_loaded')!r}")
        if cl.get("lc3_ready") is not False:
            fails.append("关闭标签后 isReady 仍为 true（就绪状态没随实例丢失）")
        if not str(cl.get("lc3_reopen", "")).find("C_MARKER_PROBE") >= 0:
            fails.append(f"重开同格式画布继承了旧 payload：{cl.get('lc3_reopen')!r}")

        # C-L4 代际过滤（审计 2026-11-03 M-27）：上一份文档的迟到事件不得写进新文档。
        # 反例很具体：切标签瞬间旧文档的 autosave 落进新文档正文（在那里被自动保存写坏）。
        # 先判握手：它没成的话后面四条全部失义（epochE 会读成 0，过滤器按"无版本信息"放行），
        # 必须单独报出来，别伪装成"过滤没生效"。
        # 每条失败都带上 `lc4_dbg`（epoch / 承载页是否收到 / 队列长度 / ack 兜底次数）——
        # 这块在"冷编译紧接着 spawn Chrome"时偶发过（headless 计时器被饿住），
        # 没有内部状态就只能猜。
        _lc4_dbg = json.dumps(cl.get("lc4_dbg") or {}, ensure_ascii=False)
        if cl.get("lc4_showBumped") is not True:
            fails.append(f"show() 没有把代际 +1（同步判断，不涉及时序） {_lc4_dbg}")
        if cl.get("lc4_handshake") is not True:
            fails.append(f"画布代际握手没完成（15s 内承载页没收到新代际 / epoch 没涨） {_lc4_dbg}")
        if cl.get("lc4_currentApplied") != "E_LIVE_EDIT":
            fails.append(f"当前代际的 autosave 没生效（过滤把正常事件也掐了？）：{cl.get('lc4_currentApplied')!r}")
        if cl.get("lc4_epochBumped") is not True:
            fails.append("换文档后代际没有 +1 / 承载页没收到新代际（ack 没生效？）")
        if cl.get("lc4_staleNotApplied") is not True:
            fails.append(f"旧代际的 autosave 写进了新文档（跨文档污染）：{cl.get('lc4_staleBody')!r}")
        if not (cl.get("lc4_staleDropped") or 0) >= 1:
            fails.append(f"旧代际事件没有被计入丢弃数：{cl.get('lc4_staleDropped')!r}")
        if cl.get("lc4_freshApplied") != "F_LIVE_EDIT":
            fails.append(f"新文档自己那一代际的 autosave 没生效：{cl.get('lc4_freshApplied')!r}")
        if cl.get("lc4_legacyApplied") != "LEGACY_NO_EPOCH":
            fails.append(
                f"没有代际信息的事件被误杀（旧承载页要能继续用）：{cl.get('lc4_legacyApplied')!r}"
            )

        # ---- 新建对话框：Mermaid 必须是第一张卡片（2026-11-04 产品要求）----
        # 顺序的真源是 `crates/app-core/src/format.rs` 的 registry（前端不再排第二次），
        # 这里钉的是**用户看到的结果**，不是实现细节。
        new_cards = ev(
            "(async () => {"
            "  DGM.dialogs.newDoc();"
            "  await new Promise(r => setTimeout(r, 150));"
            "  const names = [...document.querySelectorAll('#dialog .new-card b')].map(b => b.textContent.trim());"
            "  DGM.dialogs.close();"
            "  return JSON.stringify(names);"
            "})()"
        )
        try:
            names = json.loads(new_cards or "[]")
        except Exception:
            names = []
        if not names:
            fails.append(f"新建对话框没有渲染出格式卡片：{new_cards!r}")
        elif names[0] != "Mermaid":
            fails.append(f"新建对话框的第一张卡片应当是 Mermaid（实际顺序：{names}）")

        # ---- 追加截图：保存到云端窗口 / 登录窗口（留证用，不参与判定） ----
        # 截图走"先把视口撑到 1680×1000 再截"：`captureBeyondViewport` 在本机
        # 会静默返回空 data（原来那段就是这么一直什么都没截到的），所以显式改视口尺寸，
        # 且拿不到数据时**必须报出来**，不能又静默失败。
        def shot(name: str) -> None:
            import base64 as _b64

            try:
                # Page.enable 不能省：没开 Page 域时 captureScreenshot 会"成功"返回空 data
                # （静默失败 —— 这正是原来那段一直没截到图的原因，见 canvas_probe.py 同款调用）。
                cdp.call("Page.enable", timeout=20)
                cdp.call(
                    "Emulation.setDeviceMetricsOverride",
                    {"width": 1680, "height": 1000, "deviceScaleFactor": 1, "mobile": False},
                    timeout=10,
                )
                r = cdp.call("Page.captureScreenshot", {"format": "png"}, timeout=30)
                # `Cdp.call` 返回的已经是 result 对象本身（wait_for 里 msg.get("result")），
                # 所以是 r["data"] 而不是 r["result"]["data"] —— 后者永远取到空，是原来那句的 bug。
                data = (r or {}).get("data")
                if not data:
                    log(f"（截图 {name} 没拿到数据 —— 不影响结论）")
                    return
                SHOTS.mkdir(parents=True, exist_ok=True)
                (SHOTS / name).write_bytes(_b64.b64decode(data))
                log(f"截图：{SHOTS / name}")
            except Exception as e:
                log(f"（截图 {name} 失败，不影响结论：{e}）")

        # 关于对话框：软件介绍必须真的渲染出来。
        # 历史 bug 形态：介绍被写成"仅非 mock 模式显示"，于是原型与自检环境里永远看不到它；
        # 同时确认 mock 警告是**另起一条**（warn 样式），而不是把介绍顶掉。
        lang0 = ev("(DGM.i18n && DGM.i18n.lang) || 'zh-CN'")
        ev("(async () => { DGM.i18n.setLang('zh-CN'); DGM.i18n.apply(); DGM.dialogs.about(); "
           "await new Promise(r => setTimeout(r, 200)); return 1; })()")
        about = ev(
            "(() => { const d = document.querySelector('#dialog'); if (!d) return null; "
            "const cs = [...d.querySelectorAll('.callout')]; "
            "return JSON.stringify({ hasDesc: d.textContent.indexOf('本地优先的图表编辑器') >= 0, "
            "mockWarn: cs.some(c => c.classList.contains('warn') && c.textContent.indexOf('mock') >= 0) }); })()"
        )
        log(f"关于对话框（介绍 + mock 警告）: {about}")
        try:
            a = json.loads(about or "{}")
            if not a.get("hasDesc"):
                fails.append("关于对话框里没有软件介绍（dlg.about.desc 没渲染出来）")
            if not a.get("mockWarn"):
                fails.append("关于对话框在 mock 模式下没有另起一条 mock 警告")
        except Exception as e:
            fails.append(f"关于对话框断言解析失败：{e} / {about}")
        ev("(async () => { DGM.dialogs.close(); await new Promise(r => setTimeout(r, 80)); return 1; })()")
        ev(f"DGM.i18n.setLang({json.dumps(lang0)}); DGM.i18n.apply(); 1")

        # 供应商：添加 → 拉模型 → 加入草稿 → 保存落盘 → 删除并保存。
        model_check = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const cards = () => document.querySelectorAll('.ai-prov').length;"
            "  const st = () => (DGM.state.settings.ai.providers || []).length;"
            "  DGM.dialogs.settings('ai'); await wait(180);"
            "  const n0 = cards(), s0 = st();"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'addprov').click(); await wait(150);"
            "  document.querySelector('#ap-base').value = 'https://api.deepseek.com/v1';"
            "  document.querySelector('#ap-name').value = '自定义供应商';"
            "  document.querySelector('#ap-key').value = 'sk-probe';"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'pfetch').click(); await wait(500);"
            "  const listed = document.querySelectorAll('#ap-models input').length;"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'padd').click(); await wait(250);"
            "  const custom = [...document.querySelectorAll('.ai-prov-main b')].pop().textContent;"
            "  const n1 = cards();"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'save').click(); await wait(300);"
            "  const s1 = st();"
            "  DGM.dialogs.settings('ai'); await wait(200);"
            "  window.confirm = () => true;"
            "  [...document.querySelectorAll('[data-act^=\"delprov:\"]')].pop().click(); await wait(200);"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'save').click(); await wait(300);"
            "  const s2 = st();"
            # retry_max：设置面板要能读/写 1–3，保存后重开仍回显同一个值。
            "  DGM.dialogs.settings('ai'); await wait(200);"
            "  const rm0 = (document.querySelector('#ai-retry-max') || {}).value || '';"
            "  const rmSel = document.querySelector('#ai-retry-max');"
            "  if (rmSel) rmSel.value = '1';"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'save').click(); await wait(300);"
            "  const rmSaved = DGM.state.settings.ai.retry_max;"
            "  DGM.dialogs.settings('ai'); await wait(200);"
            "  const rm1 = (document.querySelector('#ai-retry-max') || {}).value || '';"
            "  const rmSel2 = document.querySelector('#ai-retry-max');"
            "  if (rmSel2) rmSel2.value = '3';"
            "  [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'save').click(); await wait(300);"
            "  const rmAfter = DGM.state.settings.ai.retry_max;"
            "  DGM.dialogs.close();"
            "  return JSON.stringify({ n0, n1, s0, s1, s2, listed, custom, rm0, rmSaved, rm1, rmAfter });"
            "})()"
        )
        log(f"供应商 Add/Remove: {model_check}")
        try:
            mc = json.loads(model_check or "{}")
            if mc.get("listed", 0) < 1:
                fails.append(f"拉取模型后清单是空的：{mc.get('listed')}")
            if mc.get("custom") != "自定义供应商":
                fails.append(f"供应商自定义名称没保留：{mc.get('custom')!r}")
            if mc.get("n1") != mc.get("n0", -99) + 1:
                fails.append(f"点「加入列表」后供应商卡片没 +1：{mc.get('n0')}→{mc.get('n1')}（草稿渲染断了）")
            if mc.get("s1") != mc.get("s0", -99) + 1:
                fails.append(f"保存后 settings 里供应商没 +1：{mc.get('s0')}→{mc.get('s1')}")
            if mc.get("s2") != mc.get("s0"):
                fails.append(f"删掉刚加的供应商后没回到原值：{mc.get('s0')}→{mc.get('s2')}")
            if mc.get("rm0") not in ("1", "2", "3"):
                fails.append(f"AI 设置里没有合法的 retry_max 选择框：{mc.get('rm0')!r}")
            if mc.get("rmSaved") != 1:
                fails.append(f"retry_max 保存没生效：{mc.get('rmSaved')!r}")
            if mc.get("rm1") != "1":
                fails.append(f"retry_max 重开没回显 1：{mc.get('rm1')!r}")
            if mc.get("rmAfter") != 3:
                fails.append(f"retry_max 未恢复为 3：{mc.get('rmAfter')!r}")
        except Exception as e:
            fails.append(f"供应商断言解析失败：{e} / {model_check}")

        close_alive = ev(
            "(() => { const b = document.querySelector('#win-close'); "
            "if (!b) return 'no-btn'; "
            "return 'btn-exists'; })()"
        )
        log(f"关闭按钮存在: {close_alive}")

        # ---- 断言 22：源码窗口的 Tab（光标处补到制表位）/ Shift+Tab 反缩进 / 当前行高亮 ----
        # vendor 的 basic setup 带行号与当前行高亮，但**没带 indentWithTab**：修之前按
        # Tab 走的是浏览器默认行为（焦点挪出编辑器），源码窗口里根本缩不了行。
        # 这里用真实按键 + 真实点击钉五件事：**空选区按 Tab 在光标处补到下一个制表位**
        # （2026-10-18 起；旧实现一律插在行首，于是"光标在句子中间按 Tab 整行右移"）、
        # 行首仍整档 4 空格、有选区整块缩进、焦点不跑、撤销是一步；顺带钉住
        # 「当前行高亮」的装饰确实挂在光标行上（vendor 换包时最容易悄悄丢掉的就是它 ——
        # 它是随包资产，不在本仓库构建）。
        def press(key: str, code: str, vk: int, modifiers: int = 0, times: int = 1) -> None:
            for _ in range(times):
                for t in ("keyDown", "keyUp"):
                    cdp.call(
                        "Input.dispatchKeyEvent",
                        {"type": t, "key": key, "code": code,
                         "windowsVirtualKeyCode": vk, "modifiers": modifiers},
                        timeout=15,
                    )
                drain(0.15)

        for t in ("keyDown", "keyUp"):  # 先收掉前面断言可能留着的对话框
            cdp.call(
                "Input.dispatchKeyEvent",
                {"type": t, "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27},
                timeout=15,
            )
        drain(0.2)
        src_ready = ev(
            "(async () => {"
            "  const d = DGM.state.docs.find(x => x.format === 'mermaid');"
            "  if (!d) return JSON.stringify({noDoc: true});"
            "  await DGM.state.activateDoc(d.id);"
            "  await DGM.state.setViewMode(d.id, 'split');"
            "  DGM.shell.render();"
            "  await new Promise(r => setTimeout(r, 400));"
            "  const ln = document.querySelectorAll('.cm-line')[1];"
            "  const r = ln ? ln.getBoundingClientRect() : null;"
            "  const al = document.querySelector('.cm-activeLine');"
            "  const pl = [...document.querySelectorAll('.cm-line')].find(l => !l.classList.contains('cm-activeLine'));"
            "  return JSON.stringify({"
            "    mode: DGM.state.mode(d),"
            "    lines: document.querySelectorAll('.cm-line').length,"
            "    activeLine: document.querySelectorAll('.cm-activeLine').length,"
            "    activeBg: al ? getComputedStyle(al).backgroundColor : null,"
            "    plainBg: pl ? getComputedStyle(pl).backgroundColor : null,"
            "    pos: r ? [r.left + 24, r.top + r.height / 2] : null"
            "  });"
            "})()"
        )
        log(f"源码窗口就绪: {src_ready}")
        try:
            sr = json.loads(src_ready or "{}")
            if sr.get("noDoc"):
                fails.append("没有 mermaid 文档，源码窗口断言无从下手")
            else:
                if sr.get("mode") != "split" or not sr.get("lines"):
                    fails.append(f"源码窗口没渲染（mode={sr.get('mode')} 行数={sr.get('lines')}）")
                if sr.get("activeLine") != 1:
                    fails.append(f"当前行高亮缺失：.cm-activeLine 命中 {sr.get('activeLine')} 个（应为 1）")
                # 有装饰类还不够 —— 底色得真的画出来（--accent 被改坏时 color-mix 会整条失效）
                if sr.get("activeBg") and sr.get("activeBg") == sr.get("plainBg"):
                    fails.append(f"当前行高亮没有底色：{sr.get('activeBg')}（与普通行相同）")
                if sr.get("pos"):
                    cx, cy = sr["pos"]
                    for t in ("mousePressed", "mouseReleased"):
                        cdp.call("Input.dispatchMouseEvent",
                                 {"type": t, "x": cx, "y": cy, "button": "left", "clickCount": 1}, timeout=15)
                    drain(0.25)
                    base = ev("DGM.editor.getValue()") or ""
                    line_no = int(ev("(DGM.editor.caret() || {}).line || 1") or 1)

                    def lead(s: str) -> str:
                        return s[: len(s) - len(s.lstrip(" \t"))]

                    # ① 光标处插入（2026-10-18 起：补空格对齐到下一个 tab stop —— VS Code 口径）。
                    #    Home → 行首，再右移 6 个字符 ⇒ 光标偏移 6，4 的倍数差 2 ⇒ 必须**在光标处**
                    #    补 2 个空格。旧实现会把整行右移 4 格，所以"行首空白不变"就是判别式。
                    press("Home", "Home", 36)
                    press("ArrowRight", "ArrowRight", 39, times=6)
                    pre = (ev("DGM.editor.getValue()") or "").split("\n")
                    press("Tab", "Tab", 9)
                    ts = json.loads(
                        ev(
                            "JSON.stringify({doc: DGM.editor.getValue(),"
                            " col: (DGM.editor.caret() || {}).col || 0,"
                            " focus: document.activeElement.className,"
                            " activeLine: document.querySelectorAll('.cm-activeLine').length})"
                        )
                        or "{}"
                    )
                    post = (ts.get("doc") or "").split("\n")
                    changed = [i for i in range(min(len(pre), len(post))) if pre[i] != post[i]]
                    log(f"Tab 光标处插入: 行 {line_no} | 变更行 {[i + 1 for i in changed]} | 光标列 {ts.get('col')}"
                        f" | 焦点 {ts.get('focus')}")
                    want = pre[line_no - 1][:6] + "  " + pre[line_no - 1][6:]
                    if changed != [line_no - 1] or post[line_no - 1] != want:
                        fails.append(f"Tab 没在光标处补到下一个制表位（期望 {want!r}，实得 {post[line_no - 1]!r}）")
                    if lead(post[line_no - 1]) != lead(pre[line_no - 1]):
                        fails.append("Tab 把整行右移了（行首空白变了）—— 光标处插入没生效")
                    if ts.get("col") != 9:
                        fails.append(f"插入后光标没停在补进去的空格之后（列 {ts.get('col')}，应 9）")
                    if "cm-content" not in str(ts.get("focus")):
                        fails.append(f"按 Tab 后焦点跑出了编辑器：{ts.get('focus')}")
                    if ts.get("activeLine") != 1:
                        fails.append(f"缩进后当前行高亮没了：{ts.get('activeLine')}")
                    # 撤销：Tab 插入必须是一步（userEvent=input.indent）
                    press("z", "KeyZ", 90, modifiers=2)
                    if (ev("DGM.editor.getValue()") or "") != base:
                        fails.append("Ctrl+Z 没把 Tab 插入整步撤掉")
                    # ② 行首按 Tab 仍是整档 4 空格（与旧行为一致，肌肉记忆不废）；Shift+Tab 对称
                    press("Home", "Home", 36)
                    press("Tab", "Tab", 9)
                    hs = json.loads(
                        ev(
                            "JSON.stringify({doc: DGM.editor.getValue(),"
                            " col: (DGM.editor.caret() || {}).col || 0})"
                        )
                        or "{}"
                    )
                    h_lines = (hs.get("doc") or "").split("\n")
                    if h_lines[line_no - 1] != "    " + pre[line_no - 1]:
                        fails.append(f"行首按 Tab 没插入一档 4 空格：{h_lines[line_no - 1]!r}")
                    if hs.get("col") != 5:
                        fails.append(f"行首缩进后光标位置不对（列 {hs.get('col')}，应 5）")
                    press("Tab", "Tab", 9, modifiers=8)
                    if (ev("DGM.editor.getValue()") or "") != base:
                        fails.append("Shift+Tab 与 Tab 不对称（没回到缩进前的样子）")
                    # 整块缩进：Shift+↓ 选中多行 → Tab 时每一行都动，且只动这些行
                    press("ArrowDown", "ArrowDown", 40, modifiers=8, times=2)
                    pre_block = ev("DGM.editor.getValue()") or ""
                    press("Tab", "Tab", 9)
                    block = (ev("DGM.editor.getValue()") or "").split("\n")
                    pb = pre_block.split("\n")
                    bdiff = [i for i in range(min(len(block), len(pb))) if pb[i] != block[i]]
                    log(f"整块缩进: 变更行 {[i + 1 for i in bdiff]}")
                    if len(bdiff) < 2 or any(block[i] != "    " + pb[i] for i in bdiff):
                        fails.append(f"跨行选区没整块缩进（变更行 {[i + 1 for i in bdiff]}）")
                    press("Tab", "Tab", 9, modifiers=8)  # 反缩进回原位，别影响后面的截图
                    if (ev("DGM.editor.getValue()") or "") != pre_block:
                        fails.append("整块反缩进没回到原样")
                else:
                    fails.append("源码窗口拿不到第 2 行的坐标（点不进编辑器）")
        except Exception as e:
            log(f"（断言 22 解析失败：{e}）")

        # ---- 断言 22.5：编辑器内部的面板（搜索/替换）不得浮在弹出菜单之上 ----
        # 用户报（2026-10-19）：开着源码窗口的搜索/替换面板点菜单，面板浮在菜单上面把菜单挡住。
        # 成因：CodeMirror 给 `.cm-panels` 自带 `z-index:300` —— 那是"整页最上层"的量级，
        # 而本仓的弹出菜单是 `.pop`（z-index:210）、模态遮罩是 `.overlay`（200）。
        # 这里用 elementFromPoint 直接问"叠在一起时谁在最上面"，不靠读 CSS 数字。
        # 画布承载页（drawio/Excalidraw）的浮层在 iframe 里天然隔离，只有编辑器是同文档的。
        stack = ev(
            "(async () => {"
            "  DGM.editor.openSearch();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const panel = document.querySelector('.cm-panels');"
            "  const host = document.querySelector('.code-host');"
            "  if (!panel) return JSON.stringify({noPanel: true});"
            "  const pr = panel.getBoundingClientRect();"
            # 把弹出菜单**精确**摆到面板上方（不依赖真实菜单的几何），再问谁在上层
            "  DGM.pop.show([{ label: '层叠测试' }], { x: pr.left + 30, y: pr.top + 2 }, () => {});"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const pop = document.querySelector('.pop:not([hidden])');"
            "  const qr = pop ? pop.getBoundingClientRect() : null;"
            "  const x = pr.left + 40, y = pr.top + 8;"
            "  const el = document.elementFromPoint(x, y);"
            "  const out = {"
            "    panelTop: pr.top, panelZ: getComputedStyle(panel).zIndex,"
            "    hostIsolation: host ? getComputedStyle(host).isolation : null,"
            "    popZ: pop ? getComputedStyle(pop).zIndex : null,"
            "    popCovers: !!(pop && qr && qr.top <= y && qr.bottom >= y && qr.left <= x && qr.right >= x),"
            "    top: el ? (pop && pop.contains(el) ? 'pop' : (panel.contains(el) ? 'panel' : el.className || el.tagName)) : 'none'"
            "  };"
            "  DGM.pop.hide();"
            "  const close = panel.querySelector('[name=close]');"
            "  if (close) close.click();"
            "  await new Promise(r => setTimeout(r, 150));"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"搜索面板 / 弹出菜单层叠: {stack}")
        try:
            st2 = json.loads(stack or "{}")
            if st2.get("noPanel"):
                fails.append("打不开源码窗口的搜索面板（openSearch 没接上？）")
            else:
                if not st2.get("popCovers"):
                    fails.append(f"弹出菜单没盖住搜索面板，断言失去意义：{stack}")
                elif st2.get("top") != "pop":
                    fails.append(
                        f"搜索面板浮在弹出菜单之上（面板 z-index {st2.get('panelZ')} / 菜单 {st2.get('popZ')}，"
                        f"该点最上层是 {st2.get('top')}）—— 菜单被遮挡"
                    )
        except Exception as e:
            log(f"（断言 22.5 解析失败：{e}）")
            fails.append("断言 22.5 拿不到结果（层叠关系可能整个没接上）")

        # ---- 断言 23：预览视口 —— 只有「初始化」与显式「适应视图」才自动适应 ----
        # 用户反馈（2026-10-14）：改之前每敲一个字/换一次主题都重新适应一次大小与位置，
        # 用户手动调过的缩放与平移会被抹掉。这里钉三件事：重渲染不动视口、显式适应仍然
        # 适应、换文档（= 初始化）仍然适应；顺带钉住状态栏那一项仍是「回到 100%」。
        vp_ready = ev(
            "(async () => {"
            "  window.__vpSnap = () => {"
            "    const st = document.querySelector('#canvas-stage');"
            "    return st.style.getPropertyValue('--zoom') + '|' + st.style.getPropertyValue('--pan-x');"
            "  };"
            "  const d = DGM.state.docs.find(x => x.format === 'mermaid');"
            "  if (!d) return 'no-doc';"
            "  await DGM.state.activateDoc(d.id);"
            "  await DGM.state.setViewMode(d.id, 'split');"
            "  DGM.shell.render();"
            "  await new Promise(r => setTimeout(r, 700));"
            "  return window.__vpSnap();"
            "})()"
        )
        log(f"视口适应（初始化）: {vp_ready}")
        if vp_ready in (None, "", "no-doc"):
            fails.append("预览视口断言起不来（没有 mermaid 文档？）")
        else:
            fitted = vp_ready
            zoomed = ev("(() => { DGM.preview.zoomIn(); DGM.preview.zoomIn(); return window.__vpSnap(); })()")
            if zoomed == fitted:
                fails.append(f"预览放大没接上：{fitted} → {zoomed}")
            ev("DGM.preview.schedule()")
            drain(1.2)
            after_rerender = ev("window.__vpSnap()")
            log(f"重渲染后视口: {after_rerender}（手动调过后应保持）")
            if after_rerender != zoomed:
                fails.append(f"重渲染把用户调过的缩放/位置改掉了：{zoomed} → {after_rerender}")
            # 显式「适应视图」：Ctrl+0（真实按键）→ 必须真的按画布大小适应
            press("0", "Digit0", 48, modifiers=2)
            drain(0.5)
            refit = ev("window.__vpSnap()")
            log(f"Ctrl+0 适应后: {refit}（应回到 {fitted}）")
            if refit != fitted:
                fails.append(f"Ctrl+0 没有回到适应值：{fitted} → {refit}")
            # 状态栏那一项仍是「回到 100%」（与「适应视图」是两回事）
            ev("document.querySelector('#statusbar [data-a=zoom]').click()")
            drain(0.5)
            hundred = ev("window.__vpSnap()")
            log(f"状态栏回到 100%: {hundred}")
            if str(hundred).split("|")[0] != "1":
                fails.append(f"状态栏缩放项没回到 100%：{hundred}")
            # 换文档 = 一次新的「初始化」：新文档仍要按画布适应
            fresh = ev(
                "(async () => {"
                "  await DGM.state.newDoc('mermaid');"
                "  DGM.editor.loadActive();"
                "  DGM.preview.schedule();"
                "  await new Promise(r => setTimeout(r, 900));"
                "  return window.__vpSnap();"
                "})()"
            )
            log(f"新文档（初始化）: {fresh}")
            if not fresh or fresh == hundred:
                fails.append(f"新文档没有重新适应视口：{hundred} → {fresh}")

        # ---- 断言 23b：渲染区域尺寸变化 → 自动适应（设置默认开） ----
        # 用户要求（2026-10-26）：设置里新增「渲染区域大小变化时自动适应视图」，默认开；
        # 开着时尺寸一变就等同点一次「适应视图」。钉三件事：默认开、改尺寸后真的按新视口
        # 重新适应并居中、关掉后改尺寸一动不动。尺寸改完立刻还原，别影响后面的断言。
        fit_ready = ev(
            "(async () => {"
            "  const d = DGM.state.docs.find(x => x.format === 'mermaid');"
            "  if (!d) return 'no-doc';"
            "  await DGM.state.activateDoc(d.id);"
            "  await DGM.state.setViewMode(d.id, 'split');"
            "  DGM.shell.render();"
            "  await new Promise(r => setTimeout(r, 900));"
            "  window.__fitSnap = () => {"
            "    const st = document.querySelector('#canvas-stage');"
            "    const svg = st && st.querySelector('svg');"
            "    const vp = document.querySelector('#canvas-viewport').getBoundingClientRect();"
            "    const z = parseFloat(st.style.getPropertyValue('--zoom'));"
            "    const out = { z, vw: vp.width, vh: vp.height, w: 0, want: 0, dx: 0, dy: 0 };"
            "    if (!svg) return JSON.stringify(out);"
            "    const w = svg.width.baseVal.value, h = svg.height.baseVal.value;"
            "    out.w = w;"
            "    out.want = Math.min(Math.max(Math.min((vp.width - 36) / w, (vp.height - 36) / h), 0.2), 30);"
            "    out.dx = parseFloat(st.style.getPropertyValue('--pan-x')) - (vp.width - w * z) / 2;"
            "    out.dy = parseFloat(st.style.getPropertyValue('--pan-y')) - (vp.height - h * z) / 2;"
            "    return JSON.stringify(out);"
            "  };"
            "  return JSON.stringify({ def: DGM.state.settings.editor.fit_on_resize !== false,"
            "    snap: JSON.parse(window.__fitSnap()) });"
            "})()"
        )
        log(f"尺寸适应（默认值 + 初始）: {fit_ready}")
        if fit_ready in (None, "", "no-doc"):
            fails.append("尺寸自适应断言起不来（没有 mermaid 文档？）")
        else:
            fr = json.loads(fit_ready)
            if not fr.get("def"):
                fails.append("editor.fit_on_resize 默认应为开（旧设置文件缺这个字段时也必须开）")
            # 放大、再改尺寸：必须按新视口重新适应（缩放 = 期望值，且居中）
            cdp.send("Emulation.setDeviceMetricsOverride",
                     {"width": 1120, "height": 820, "deviceScaleFactor": 1, "mobile": False})
            drain(0.6)
            after = json.loads(ev("window.__fitSnap()") or "{}")
            log(f"尺寸适应（改小窗口）: {fr.get('snap')} → {after}")
            if not after.get("w"):
                fails.append("改尺寸后舞台上没有图（断言无效）")
            elif abs(after.get("z", 0) - after.get("want", -1)) > 1e-2:
                fails.append(f"改尺寸后没有按新视口适应：z={after.get('z')} want={after.get('want')}")
            elif abs(after.get("dx", 99)) > 1.5 or abs(after.get("dy", 99)) > 1.5:
                fails.append(f"改尺寸后没有居中：dx={after.get('dx')} dy={after.get('dy')}")
            elif abs(after.get("z", 0) - fr["snap"].get("z", 0)) < 1e-6:
                fails.append(f"改尺寸后缩放没变（自动适应没接上）：{fr['snap']} → {after}")
            # 关掉设置 → 改尺寸不再动视口
            ev("DGM.state.patchSettings({ editor: { fit_on_resize: false } })")
            drain(0.4)
            cdp.send("Emulation.setDeviceMetricsOverride",
                     {"width": 1280, "height": 900, "deviceScaleFactor": 1, "mobile": False})
            drain(0.6)
            off = json.loads(ev("window.__fitSnap()") or "{}")
            log(f"尺寸适应（设置关掉）: {after} → {off}")
            if abs(off.get("z", 0) - after.get("z", 0)) > 1e-6:
                fails.append(f"设置关掉后仍在改缩放：{after.get('z')} → {off.get('z')}")
            # 还原：尺寸回到探针基准、设置回到默认开
            cdp.send("Emulation.setDeviceMetricsOverride",
                     {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False})
            ev("DGM.state.patchSettings({ editor: { fit_on_resize: true } })")
            drain(0.6)

        # ---- 断言 24：AI「有 token、没有正文」不再是空气泡 ----
        # 2026-10-14 用户报的 bug：用思考型模型改图，token 记了 2000+，对话里一个字都没有。
        # 根因：客户端只认 `delta.content`，把整条流的 `reasoning_content` 全丢了（真机抓包
        # 见 crates/ai/src/provider.rs 的 reasoning_content_frames_are_kept：104 帧全是思考）。
        # mock 里用 prompt 带 `[think]` 复现同一形态：先流思考、再以"没有正文"收尾 ——
        # 界面必须给出思考进度 + 一句说清为什么没有正文，而不是留一个空气泡。
        think = ev(
            "(async () => {"
            "  const before = DGM.state.usage.completion;"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 150));"
            "  const ta = document.querySelector('#ai-input');"
            "  ta.value = '[think] 把配色改成暗色';"
            "  ta.dispatchEvent(new Event('input', { bubbles: true }));"  # 让发送按钮解禁（真实路径）
            "  document.querySelector('#ai-send').click();"
            "  await new Promise(r => setTimeout(r, 2500));"
            "  const s = document.querySelector('#ai-stream');"
            "  const notice = s.querySelector('.bubble.notice');"
            "  return JSON.stringify({"
            "    think: s.querySelectorAll('.think').length,"
            "    thinkBody: ((s.querySelector('.think-body') || {}).textContent || '').slice(0, 40),"
            "    notice: notice ? notice.textContent : '',"
            "    tokens: DGM.state.usage.completion - before"
            "  });"
            "})()"
        )
        log(f"思考型模型（无正文）: {think}")
        try:
            tk = json.loads(think or "{}")
            if not tk.get("think"):
                fails.append("思考型模型这一轮没有显示思考块（reasoning 又被丢了？）")
            if not tk.get("thinkBody"):
                fails.append("思考原文没有显示出来（用户只能看到一行摘要）")
            if not tk.get("notice"):
                fails.append("没有正文时界面没给任何说明（空气泡 = 用户报的 bug 原形）")
            elif "2088" not in tk.get("notice", ""):
                fails.append(f"说明里没带上思考 token 数：{tk.get('notice')}")
            if not (tk.get("tokens") or 0) > 0:
                fails.append(f"用量没记上（这一轮真的花了 token）：{tk.get('tokens')}")
        except Exception as e:
            log(f"（断言 24 解析失败：{e}）")

        # ---- 断言 25：渲染校验回环（渲染失败 → 自动修正一次；关掉开关就不修） ----
        # 设置里那个「渲染失败时把报错原文发回模型修正一次」的开关，在接上这条链路之前
        # 是个**空开关**：UI 上是开的，行为上什么都不做（全仓没有一处读 `render_retry`）。
        # 这里钉三件事：
        #   ① 坏语法落地后真的自动补发了一次（多一条 sys 提示 + 多一条回复）；
        #   ② 修正结果**自动落回文档**，不需要用户再点一次「应用」；
        #   ③ 关掉开关后**一次都不补发** —— 第二次是真实计费的调用，用户有权拒绝。
        # mock 夹具见 ipc.js `_aiText` 的 `[bad]` 分支（第一版坏语法、修正那版好语法）。
        def retry_round() -> str:
            return ev(
                "(async () => {"
                "  const s = document.querySelector('#ai-stream');"
                "  const snap = () => ({"
                "    msgs: s.querySelectorAll('.msg').length,"
                "    sys: s.querySelectorAll('.msg.sys').length,"
                "    body: DGM.editor.getValue() || ''"
                "  });"
                "  const d = DGM.state.docs.find(x => x.format === 'mermaid');"
                "  if (!d) return 'no-doc';"
                "  await DGM.state.activateDoc(d.id);"
                "  DGM.ai.focus('generate');"
                "  await new Promise(r => setTimeout(r, 250));"
                "  const before = snap();"
                "  const ta = document.querySelector('#ai-input');"
                "  ta.value = '[bad] 随便画一张';"
                "  ta.dispatchEvent(new Event('input', { bubbles: true }));"
                "  document.querySelector('#ai-send').click();"
                "  await new Promise(r => setTimeout(r, 2200));"  # 等第一版流完
                "  await DGM.ai.applyLast();"  # 落地 → 渲染失败 → 触发回环
                "  await new Promise(r => setTimeout(r, 4500));"  # 等自动修正那一轮跑完
                "  const after = snap();"
                "  return JSON.stringify({"
                "    dMsgs: after.msgs - before.msgs,"
                "    dSys: after.sys - before.sys,"
                "    body: after.body"
                "  });"
                "})()"
            )

        on_run = retry_round()
        log(f"渲染回环（开关开）: {on_run}")
        try:
            r = json.loads(on_run or "{}")
            if r.get("dSys") != 1:
                fails.append(f"渲染失败后没自动补发修正（sys 提示 {r.get('dSys')} 条，应为 1）")
            if (r.get("dMsgs") or 0) < 4:
                fails.append(f"自动修正没产生新回复（本轮只多了 {r.get('dMsgs')} 条消息）")
            if "([结束])" not in (r.get("body") or ""):
                fails.append("自动修正的结果没落回文档（还停在那版坏语法上）")
        except Exception as e:
            log(f"（断言 25 解析失败：{e}）")

        off_state = ev(
            "(async () => {"
            "  await DGM.state.patchSettings({ ai: { render_retry: false } });"
            "  await new Promise(r => setTimeout(r, 150));"
            "  return DGM.state.ai().render_retry === false ? 'off' : 'still-on';"
            "})()"
        )
        if off_state != "off":
            fails.append(f"渲染重试开关没关掉：{off_state}")
        else:
            off_run = retry_round()
            log(f"渲染回环（开关关）: {off_run}")
            try:
                r = json.loads(off_run or "{}")
                if r.get("dSys") != 0:
                    fails.append(f"关掉开关后仍然自动补发（sys {r.get('dSys')} 条）—— 第二次是真实计费调用")
                if (r.get("dMsgs") or 0) > 2:
                    fails.append(f"关掉开关后仍多出 {r.get('dMsgs')} 条消息（应只有本轮的用户+回复）")
            except Exception as e:
                log(f"（断言 25 关闭态解析失败：{e}）")
            # 复原：开关打开 + 文档回到可渲染的正文（后面的截图不该拍到错误面板）
            ev(
                "(async () => {"
                "  await DGM.state.patchSettings({ ai: { render_retry: true } });"
                "  await DGM.editor.applyBody('flowchart TD\\n    A([开始]) --> B[第一步]\\n    B --> C{判断}\\n    C --> D([结束])');"
                "  await new Promise(r => setTimeout(r, 500));"
                "  return 1;"
                "})()"
            )

        # ---- 断言 25.5：用户自己改出来的渲染失败，AI 不许主动改 ----
        # 用户报（2026-10-19）：不是 AI 造成的正文变更，AI 不该主动去改。
        # 原先只看"布防状态"（retryCtx 由 `applyBlock` 布防），于是：AI 落一版 → 用户接着手写成
        # 语法错 → 自动修正把用户的编辑整块覆盖掉。现在多一道：出错时正文必须**还是 AI 落的那
        # 一版**才修（见 ai.js::onRenderError 的第 ③ 道闸）。
        # 这里模拟"用户手改"：只走编辑器 + setBodyNow（**不**经过 applyBlock，所以不会重新布防）。
        user_edit = ev(
            "(async () => {"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const d = DGM.state.docs.find(x => x.format === 'mermaid');"
            "  if (!d) return 'no-doc';"
            "  await DGM.state.activateDoc(d.id);"
            "  const s = document.querySelector('#ai-stream');"
            "  const before = { msgs: s.querySelectorAll('.msg').length, body: DGM.editor.getValue() || '' };"
            "  const bad = 'flowchart TD\\n    A([开始]) --> B{判断\\n';"   # 用户敲漏了花括号
            "  DGM.editor.setValue(bad);"
            "  await DGM.state.setBodyNow(d.id, bad);"
            "  DGM.preview.schedule();"
            "  await new Promise(r => setTimeout(r, 5000));"   # 自动修正若发生，这段时间足够跑完
            "  const after = { msgs: s.querySelectorAll('.msg').length, body: DGM.editor.getValue() || '' };"
            "  return JSON.stringify({"
            "    dMsgs: after.msgs - before.msgs,"
            "    kept: after.body.includes('B{判断') && !after.body.includes('B{判断}'),"
            "    body: after.body.slice(0, 60)"
            "  });"
            "})()"
        )
        log(f"用户手改不被 AI 自动改: {user_edit}")
        try:
            r = json.loads(user_edit or "{}")
            if r == "no-doc":
                fails.append("没有 mermaid 文档，断言 25.5 无从下手")
            else:
                if (r.get("dMsgs") or 0) != 0:
                    fails.append(f"用户自己改出的语法错触发了 AI 主动修改（多出 {r.get('dMsgs')} 条消息）")
                if not r.get("kept"):
                    fails.append(f"用户手写的正文被改掉了：{r.get('body')}")
        except Exception as e:
            log(f"（断言 25.5 解析失败：{e}）")
            fails.append("断言 25.5 拿不到结果")
        # 复原成可渲染的正文（后面的截图不该拍到错误面板）
        ev(
            "(async () => {"
            "  await DGM.editor.applyBody('flowchart TD\\n    A([开始]) --> B[第一步]\\n    B --> C{判断}\\n    C --> D([结束])');"
            "  await new Promise(r => setTimeout(r, 400));"
            "  return 1;"
            "})()"
        )

        # ---- 断言 26：多轮消息真的把前序轮次带上了 ----
        # 阶段二之前这里是**单轮**：`build_messages` 每次只产出 system + 一条 user，
        # 界面上那个"对话"只是转录显示、不参与请求。这条断言钉住两个方向：
        # 第一轮带 0 条、第二轮带 2 条（上一轮的用户 + 回复）。
        # mock 夹具 `[hist]` 把"收到几条前序轮次"原样回报（见 ipc.js `_aiText`）。
        hist = ev(
            "(async () => {"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  DGM.ai.clear();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const ta = document.querySelector('#ai-input');"
            "  const send = async (v) => {"
            "    ta.value = v;"
            "    ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "    document.querySelector('#ai-send').click();"
            "    await new Promise(r => setTimeout(r, 1800));"
            "  };"
            "  await send('[hist] 第一句');"
            "  await send('[hist] 第二句');"
            "  const txt = (document.querySelector('#ai-stream').textContent) || '';"
            "  return JSON.stringify({"
            "    first: txt.includes('前序轮次 0 条'),"
            "    second: txt.includes('前序轮次 2 条'),"
            "    tail: txt.slice(-80)"
            "  });"
            "})()"
        )
        log(f"多轮前序轮次: {hist}")
        try:
            r = json.loads(hist or "{}")
            if not r.get("first"):
                fails.append("第一轮不该带前序轮次（或多轮链路没接上）")
            if not r.get("second"):
                fails.append(f"第二轮没把上一轮带上去（单轮重建 messages）：{r.get('tail')}")
        except Exception as e:
            log(f"（断言 26 解析失败：{e}）")
            fails.append("断言 26 拿不到结果（多轮消息链路可能整个没接上）")

        # ---- 断言 26.5：外部文件作为上下文（按钮选文件 → 进请求） ----
        # 「把某个文件给 AI 看」这条链在浏览器原型里能整条走通：点输入框上方那颗文件按钮
        # → 系统对话框（这里把 pickPaths 换成桩，其余全是真的）→ `file_read_text` → chip
        # → 请求体里的 `files`。mock 的 `[ctx]` 夹具把请求里的附件原样回显（见 ipc.js `_aiText`），
        # 所以这里断言的是**请求真的带上了文件内容**，不是"界面上多了个 chip"。
        ctxprobe = ev(
            "(async () => {"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  DGM.ai.clear();"
            "  await new Promise(r => setTimeout(r, 200));"
            "  const out = {};"
            "  const btn = document.querySelector('#ai-file-pick');"
            "  out.btnExists = !!btn;"
            "  out.btnAfterContext = !!(btn && document.querySelector('#ai-context') &&"
            "    (document.querySelector('#ai-context').compareDocumentPosition(btn) & Node.DOCUMENT_POSITION_FOLLOWING));"
            # ① 取消选择：不该有任何副作用（chip 数不变）
            "  const orig = DGM.ipc.dialog.pickPaths;"
            "  DGM.ipc.dialog.pickPaths = async () => [];"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  out.afterCancel = DGM.ai.contextFiles().length;"
            # ② 选中一个文件：进上下文
            "  DGM.ipc.dialog.pickPaths = async () => ['E:/ref/需求说明.md'];"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 400));"
            "  out.n1 = DGM.ai.contextFiles().length;"
            "  out.chips = (document.querySelector('#ai-attachments').textContent) || '';"
            # ③ 再选同一个：去重拒绝（数量不变）
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  out.n2 = DGM.ai.contextFiles().length;"
            # ④ 读不到的文件：如实拒绝、不进列表
            "  DGM.ipc.dialog.pickPaths = async () => ['E:/ref/nope.md'];"
            "  btn.click();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  out.n3 = DGM.ai.contextFiles().length;"
            "  DGM.ipc.dialog.pickPaths = orig;"
            # ⑤ 发一轮：mock 的 [ctx] 夹具回显请求里的附件
            "  const ta = document.querySelector('#ai-input');"
            "  ta.value = '[ctx] 按这份需求画一张';"
            "  ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "  document.querySelector('#ai-send').click();"
            "  await new Promise(r => setTimeout(r, 1800));"
            "  const txt = (document.querySelector('#ai-stream').textContent) || '';"
            "  out.echo = txt.includes('附加文件 1 个') && txt.includes('第一行内容');"
            "  out.tail = txt.slice(-140);"
            "  DGM.ai.removeContextFile('E:/ref/需求说明.md');"
            "  out.n4 = DGM.ai.contextFiles().length;"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"外部文件作为上下文: {ctxprobe}")
        try:
            r = json.loads(ctxprobe or "{}")
            if not r.get("btnExists"):
                fails.append("AI 输入框那排没有「选择文件」按钮")
            if not r.get("btnAfterContext"):
                fails.append("「选择文件」按钮没有排在「把当前图作为上下文」之后")
            if r.get("afterCancel") != 0:
                fails.append("取消选择（对话框返回空）却加进了上下文")
            if r.get("n1") != 1:
                fails.append("点按钮选文件后没进上下文（file_read_text 或 chip 链路断了）")
            if "需求说明.md" not in (r.get("chips") or ""):
                fails.append(f"chip 上没显示文件名：{r.get('chips')}")
            if r.get("n2") != 1:
                fails.append("重复附加同一路径被重复入列了（去重没生效）")
            if r.get("n3") != 1:
                fails.append("读不到的文件被塞进了上下文（失败路径没拦住）")
            if not r.get("echo"):
                fails.append(f"附加文件的内容没进请求（files 没上行）：{r.get('tail')}")
            if r.get("n4") != 0:
                fails.append("移除后上下文没清空")
        except Exception as e:
            log(f"（断言 26.5 解析失败：{e}）")
            fails.append("断言 26.5 拿不到结果（外部文件上下文链路可能整个没接上）")

        # ---- 断言 26.6：「解图」只读页签（独立桶）+ 单条消息操作 ----
        # 2026-10-26 拍板：解释图从「改图」里独立出来，成为第 4 个页签「解图」。
        # 这里钉住：四个页签都在、解图的空态有主按钮 + 3 个角度词、角度词直接发 explain
        # （不是填输入框走 generate）、回复落在 explain 桶里且没有代码卡、删除整轮成对。
        explain_probe = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const d = await DGM.state.newDoc('mermaid');"
            "  await DGM.state.setBodyNow(d.id, 'flowchart TD\\n  A[a] --> B[b]\\n');"
            "  DGM.ai.focus('explain'); await wait(250);"
            "  DGM.ai.clear(); await wait(200);"
            "  const sliderBtns = [...document.querySelectorAll('#ai-intent-slider button[data-intent]')].map((b) => b.dataset.intent);"
            "  const emptyBtns = [...document.querySelectorAll('#ai-stream .ai-empty button')].map((b) => b.dataset.a || '');"
            "  const chip = document.querySelector('#ai-stream .ai-empty button[data-a=\"ask:risk\"]');"
            "  if (chip) chip.click();"
            "  await wait(150);"
            "  for (let i = 0; i < 50 && DGM.state.ui.aiBusy; i++) await wait(100);"
            "  await wait(250);"
            "  /* 再发一轮：用户消息的删除要成对移除，同时保留一轮给 assistant 的删除断言用。 */"
            "  const taMore = document.querySelector('#ai-input');"
            "  taMore.value = '再补一条';"
            "  taMore.dispatchEvent(new Event('input', { bubbles: true }));"
            "  document.querySelector('#ai-send').click();"
            "  await wait(150);"
            "  for (let i = 0; i < 50 && DGM.state.ui.aiBusy; i++) await wait(100);"
            "  await wait(250);"
            "  const msgs = [...document.querySelectorAll('#ai-stream .msg')];"
            "  /* 一条时间线后，第二句会被自动判成改图；Markdown 断言必须盯住第一轮 explain 回复。 */"
            "  const bot = [...msgs].find((m) => m.classList.contains('bot'));"
            "  const md0 = bot && bot.querySelector('.md-view');"
            "  const mdDefault = !!(md0 && md0.querySelector('.md-preview') && !md0.querySelector('.md-source'));"
            "  const mdHeading = !!(md0 && md0.querySelector('.md-preview h2'));"
            "  const mdStrong = !!(md0 && md0.querySelector('.md-preview strong'));"
            "  const mdTable = !!(md0 && md0.querySelector('.md-preview table'));"
            "  const srcBtn = md0 && md0.querySelector('.md-seg-btn[data-md=\"source\"]');"
            "  if (srcBtn) srcBtn.click();"
            "  await wait(120);"
            "  const bot2 = [...document.querySelectorAll('#ai-stream .msg')].find((m) => m.classList.contains('bot'));"
            "  const md1 = bot2 && bot2.querySelector('.md-view');"
            "  const mdSrc = md1 && md1.querySelector('.md-src');"
            "  const mdSourceOn = !!(md1 && mdSrc && mdSrc.textContent.indexOf('## ') === 0 && !md1.querySelector('.md-preview'));"
            "  const prevBtn = md1 && md1.querySelector('.md-seg-btn[data-md=\"preview\"]');"
            "  if (prevBtn) prevBtn.click();"
            "  await wait(120);"
            "  const bot3 = [...document.querySelectorAll('#ai-stream .msg')].find((m) => m.classList.contains('bot'));"
            "  const mdBack = !!(bot3 && bot3.querySelector('.md-view .md-preview'));"
            "  const partial = DGM.markdown.render('## ');"
            "  const mdPartial = typeof partial === 'string' && partial.indexOf('##') >= 0;"
            "  const unsafe = DGM.markdown.render('<img src=x onerror=alert(1)> [x](javascript:alert(1))');"
            "  const mdSafe = unsafe.indexOf('<img') === -1 && unsafe.indexOf('<a ') === -1"
            "    && unsafe.indexOf('javascript:alert(1)') >= 0;"
            "  const cards = bot ? bot.querySelectorAll('.code-card').length : -1;"
            "  const applyBtn = bot ? bot.querySelectorAll('.code-card .apply, [data-a=apply]').length : -1;"
            "  const acts = bot ? bot.querySelectorAll('.msg-acts .msg-act').length : -1;"
            "  const turns = DGM.ai.turnsFor();"
            "  const hasExplain = turns.some((t) => t.intent === 'explain');"
            "  const cmd = DGM.commands.list().some((c) => c.id === 'ai.explain');"
            "  const headBtn = !!document.querySelector('#pane-preview #btn-explain');"
            "  const iconOnly = (b) => !!b && !(b.textContent || '').trim() && !!b.querySelector('svg');"
            "  const botCopyIcon = iconOnly(bot && bot.querySelector('.msg-head .msg-copy'));"
            "  const userMsg = msgs.find((m) => m.classList.contains('user'));"
            "  const userCopy = userMsg && userMsg.querySelector('.msg-head .msg-copy');"
            "  const userCopyIcon = iconOnly(userCopy);"
            "  const userEdit = userMsg && userMsg.querySelector('.msg-act:not(.msg-copy)');"
            "  const copyInActs = !!userCopy && !!userCopy.closest('.msg-acts');"
            "  const copySameCls = !!userCopy && !!userEdit"
            "    && userCopy.classList.contains('msg-act') && userEdit.classList.contains('msg-act');"
            "  const copySameGroup = !!userCopy && !!userEdit"
            "    && userCopy.closest('.msg-acts') === userEdit.closest('.msg-acts');"
            "  const copySamePad = !!userCopy && !!userEdit"
            "    && getComputedStyle(userCopy).padding === getComputedStyle(userEdit).padding;"
            "  const oldWrite = DGM.clip.write;"
            "  const copied = [];"
            "  DGM.clip.write = async (txt) => { copied.push(String(txt)); return true; };"
            "  if (userCopy) userCopy.click();"
            "  await wait(80);"
            "  DGM.clip.write = oldWrite;"
            "  const userCopyOk = copied.length === 1 && copied[0].indexOf('设计风险') >= 0;"
            "  /* 用户消息上的「编辑并重发」「删除」必须真的动到那一轮（用户 2026-10-27 报："
            "     拷贝好使、旁边两个按钮点了没反应 —— 根因是 userMsg 没带 m，turnRange 找不到）。 */"
            "  const userBubble = userMsg && userMsg.querySelector('.bubble');"
            "  const userText = userBubble ? userBubble.textContent.trim() : '';"
            "  if (userEdit) userEdit.click();"
            "  await wait(250);"
            "  const userEditPre = document.querySelector('#ai-input').value;"
            "  const userEditIntent = DGM.state.ui.aiIntentOverride;"
            "  const taEdit = document.querySelector('#ai-input');"
            "  if (taEdit) { taEdit.value = ''; taEdit.dispatchEvent(new Event('input', { bubbles: true })); }"
            "  const beforeUserDel = document.querySelectorAll('#ai-stream .msg').length;"
            "  const userNow = document.querySelector('#ai-stream .msg.user');"
            "  const userDelBtn = userNow && userNow.querySelector('.msg-acts .msg-act:last-child');"
            "  if (userDelBtn) userDelBtn.click();"
            "  await wait(300);"
            "  const userDel = beforeUserDel - document.querySelectorAll('#ai-stream .msg').length;"
            "  const botNow = [...document.querySelectorAll('#ai-stream .msg')]"
            "    .reverse().find((m) => m.classList.contains('bot'));"
            "  const beforeDel = document.querySelectorAll('#ai-stream .msg').length;"
            "  const del = botNow && botNow.querySelector('.msg-acts .msg-act:last-child');"
            "  if (del) del.click();"
            "  await wait(300);"
            "  const afterDel = document.querySelectorAll('#ai-stream .msg').length;"
            "  DGM.dialogs.close();"
            "  await DGM.state.closeDoc(d.id);"
            "  return JSON.stringify({ hasFn: typeof DGM.ai.explain === 'function', tabs, emptyBtns,"
            "    sliderBtns, hasExplain, cards, applyBtn, acts,"
            "    deleted: beforeDel - afterDel, delFound: !!del, userDel, userEditPre, userText,"
            "    cmd, headBtn, mdDefault, mdHeading, mdStrong, userEditIntent,"
            "    mdTable, mdSourceOn, mdBack, mdPartial, mdSafe, botCopyIcon, userCopyIcon, userCopyOk,"
            "    copyInActs, copySameCls, copySameGroup, copySamePad });"
            "})()"
        )
        log(f"Explain / 消息操作: {explain_probe}")
        try:
            ep = json.loads(explain_probe or "{}")
            if not ep.get("hasFn"):
                fails.append("DGM.ai.explain 不存在")
            if ep.get("sliderBtns") != ["generate", "vision", "review", "explain"]:
                fails.append(f"AI 意图滑块不是四档：{ep.get('sliderBtns')}")
            btns = ep.get("emptyBtns") or []
            if btns[:1] != ["ctx"] or len(btns) != 4:
                fails.append(f"解图空态应有 1 个主按钮 + 3 个角度词，实际 {btns}")
            if not ep.get("hasExplain"):
                fails.append("解释这一轮的意图没有记成 explain")
            if ep.get("cards") != 0:
                fails.append(f"Explain 回复仍渲染了代码卡：{ep.get('cards')}")
            if ep.get("applyBtn") != 0:
                fails.append(f"Explain 回复出现了应用按钮：{ep.get('applyBtn')}")
            if (ep.get("acts") or 0) < 2:
                fails.append(f"消息操作栏没有重试/删除按钮：{ep.get('acts')}")
            if ep.get("deleted") != 2:
                fails.append(f"删除整轮没有同时移除 user+assistant：{ep.get('deleted')}")
            if not ep.get("cmd"):
                fails.append("命令面板里没有 ai.explain（菜单/快捷键/命令面板三条入口靠它）")
            if not ep.get("headBtn"):
                fails.append("预览顶栏没有「解图」按钮（#btn-explain）")
            if not ep.get("mdDefault"):
                fails.append("解图回复默认不是 Markdown 预览")
            if not (ep.get("mdHeading") and ep.get("mdStrong") and ep.get("mdTable")):
                fails.append(
                    f"Markdown 预览没有渲染标题/加粗/表格：h2={ep.get('mdHeading')} "
                    f"strong={ep.get('mdStrong')} table={ep.get('mdTable')}"
                )
            if not ep.get("mdSourceOn"):
                fails.append("切到「源码」后没有显示 Markdown 原文")
            if not ep.get("mdBack"):
                fails.append("从「源码」切回「预览」失败")
            if not ep.get("mdPartial"):
                fails.append("Markdown 渲染器在半截标题（流式常见前缀）上会卡住或丢字")
            if not ep.get("mdSafe"):
                fails.append("Markdown 预览把模型输出的 HTML 或 javascript: 链接当成了可执行内容")
            if not ep.get("botCopyIcon"):
                fails.append("AI 回复的「拷贝源码」不是纯图标按钮")
            if not ep.get("userCopyIcon"):
                fails.append("用户消息缺少纯图标的拷贝按钮")
            if not ep.get("userCopyOk"):
                fails.append("用户消息的拷贝按钮没有把输入内容写进剪贴板")
            if not ep.get("copyInActs") or not ep.get("copySameGroup"):
                fails.append("拷贝按钮没和「编辑并重发」等操作放在同一个 .msg-acts 组里（样式会再次跑偏）")
            if not ep.get("copySameCls") or not ep.get("copySamePad"):
                fails.append("拷贝按钮与相邻操作按钮的类名/padding 不一致")
            if not ep.get("userEditPre") or ep.get("userEditPre") != ep.get("userText"):
                fails.append(f"用户消息的「编辑并重发」没把原文填回输入框：{ep.get('userEditPre')!r} vs {ep.get('userText')!r}")
            if ep.get("userEditIntent") != "explain":
                fails.append(f"「编辑并重发」没有恢复原意图：{ep.get('userEditIntent')}")
            if ep.get("userDel") != 2:
                fails.append(f"用户消息的「删除这一轮」没有成对移除：{ep.get('userDel')}")
        except Exception as e:
            log(f"（断言 26.6 解析失败：{e}）")
            fails.append("断言 26.6 拿不到结果（Explain 或消息操作链路可能没接上）")

        # ---- 断言 26.7：识图 Ctrl+V 粘贴 ----
        # 用合成 paste 事件喂一张 1×1 PNG，验证全局监听、FileReader、压缩/缩略图链路。
        vision_probe = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  DGM.dialogs.vision(); await wait(250);"
            "  const dz = document.querySelector('.dropzone');"
            "  const b64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/p9sAAAAASUVORK5CYII=';"
            "  const bin = atob(b64);"
            "  const bytes = new Uint8Array(bin.length);"
            "  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);"
            "  const file = new File([bytes], 'probe.png', { type: 'image/png' });"
            "  const evt = new Event('paste', { bubbles: true });"
            "  Object.defineProperty(evt, 'clipboardData', { value: { items: [{ type: 'image/png', getAsFile: () => file }] } });"
            "  document.dispatchEvent(evt);"
            "  for (let i = 0; i < 30 && dz && !dz.classList.contains('picked'); i++) await wait(100);"
            "  const picked = !!(dz && dz.classList.contains('picked'));"
            "  const hasImg = !!(dz && dz.querySelector('img'));"
            "  const count1 = (DGM.state.ui.aiAttachments || []).length;"
            "  document.dispatchEvent(evt);"
            "  await wait(500);"
            "  const count2 = (DGM.state.ui.aiAttachments || []).length;"
            "  const multiText = !!(dz && dz.textContent.indexOf('2 张') >= 0);"
            "  DGM.dialogs.close(); await wait(100);"
            "  const closed = document.getElementById('overlay-dialog').hidden;"
            "  stateUiAttachmentReset();"
            "  return JSON.stringify({ picked, hasImg, count1, count2, multiText, closed });"
            "  function stateUiAttachmentReset() { try { DGM.state.ui.aiAttachments = []; DGM.ai.render(); } catch (e) {} }"
            "})()"
        )
        log(f"识图粘贴: {vision_probe}")
        try:
            vp = json.loads(vision_probe or "{}")
            if not vp.get("picked"):
                fails.append("Ctrl+V 粘贴没有把图片放进识图 dropzone")
            if not vp.get("hasImg"):
                fails.append("粘贴后 dropzone 没有缩略图")
            if vp.get("count1") != 1:
                fails.append(f"第一次粘贴后附件数不是 1：{vp.get('count1')}")
            if vp.get("count2") != 2:
                fails.append(f"第二次粘贴后附件数不是 2：{vp.get('count2')}")
            if not vp.get("multiText"):
                fails.append("两张图时 dropzone 没有显示“2 张”提示")
            if not vp.get("closed"):
                fails.append("识图弹窗关闭后遮罩没有隐藏")
        except Exception as e:
            log(f"（断言 26.7 解析失败：{e}）")
            fails.append("断言 26.7 拿不到结果（识图粘贴链路可能没接上）")

        # ---- 断言 26.8：line-hops 不得把 linkStyle 的虚线改成实线 ----
        # 2026-10-27 用户报：diagramon 里两条 `-.->` 是实线，mermaid.ai/live 正确。
        # 根因是 mermaid 12.2.0 的 line-hops 后处理把经过交叉点的边重写成
        # `stroke-dasharray: 0 0 <len> <marker>`，连 linkStyle 的 dasharray 一起覆盖。
        # 这里用同形态的小图钉住修复（renderMermaid 里关掉 lineHops）。
        dash_probe = ev(
            "(async () => {"
            "  const wait = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const oldLook = DGM.state.settings.mermaid && DGM.state.settings.mermaid.look;"
            "  await DGM.state.patchSettings({ mermaid: { look: 'neo' } });"
            "  const d = await DGM.state.newDoc('mermaid');"
            "  await DGM.state.setBodyNow(d.id, 'flowchart TB\\n"
            "    subgraph HUB[\"HUB\"]\\n"
            "        direction TB\\n"
            "        DataPlatform[\"Data\"]\\n"
            "        VideoSvc[\"Video\"]\\n"
            "        FileSvc[\"File\"]\\n"
            "        IotHub[\"Iot\"]\\n"
            "        AiPlatform[\"AI\"]\\n"
            "    end\\n"
            "    BizApps[\"Biz\"]\\n"
            "    DataPlatform --> BizApps\\n"
            "    VideoSvc --> BizApps\\n"
            "    FileSvc --> BizApps\\n"
            "    DataPlatform -.-> AiPlatform\\n"
            "    VideoSvc -.-> AiPlatform\\n"
            "    FileSvc -.-> AiPlatform\\n"
            "    IotHub -.-> AiPlatform\\n"
            "    linkStyle 3,4,5,6 stroke:#7b2fa8,stroke-width:2px,stroke-dasharray: 6 4');"
            "  await DGM.state.activateDoc(d.id);"
            "  await DGM.state.setViewMode(d.id, 'split');"
            "  DGM.editor.loadActive(); DGM.preview.schedule();"
            "  await wait(1400);"
            "  const paths = [...document.querySelectorAll('#canvas-stage svg path[data-edge]')];"
            "  const ai = paths.filter((p) => /AiPlatform/.test(p.getAttribute('data-id') || ''));"
            "  const dashes = ai.map((p) => ({ id: p.getAttribute('data-id'), dash: getComputedStyle(p).strokeDasharray }));"
            "  const allDashed = ai.length === 4 && dashes.every((x) => /^6px/.test(x.dash));"
            "  await DGM.state.closeDoc(d.id);"
            "  await DGM.state.patchSettings({ mermaid: { look: oldLook || 'auto' } });"
            "  return JSON.stringify({ n: ai.length, dashes, allDashed });"
            "})()"
        )
        log(f"虚线保持（line-hops）: {dash_probe}")
        try:
            dp = json.loads(dash_probe or "{}")
            if dp.get("n") != 4:
                fails.append(f"虚线回归夹具没找到 4 条 AI 连线：{dp.get('dashes')}")
            elif not dp.get("allDashed"):
                fails.append(f"linkStyle 的虚线被 line-hops 改成了实线：{dp.get('dashes')}")
        except Exception as e:
            log(f"（断言 26.8 解析失败：{e}）")
            fails.append("断言 26.8 拿不到结果（预览渲染或虚线样式链路可能没接上）")

        # ---- 断言 27：会话按文档持久化（写盘 → 读回 → 按文档分开） ----
        # 阶段三之前：`conversations_dir()` 全仓零读写（只建了个空目录），而对话框的说明
        # 却写着"按文档稳定身份持久化（真实实现里路径 SHA256）"。这条断言钉住四件事：
        #   ① 一轮对话结束后**真的存了**（读回来的 turns 里有 user + assistant）；
        #   ② assistant 那条带上了模型名（否则还原后就只剩一句无出处的文本）；
        #   ③ 以磁盘为准重载后，内存条数与磁盘一致（读路径真的接通了）；
        #   ④ **按文档分开**：新开一份文档，它的会话是空的（不是把上一份带过来）。
        conv = ev(
            "(async () => {"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 150));"
            "  DGM.ai.clear();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const d = DGM.state.activeDoc();"
            "  if (!d) return 'no-doc';"
            "  const ta = document.querySelector('#ai-input');"
            "  ta.value = '画一张流程';"
            "  ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "  document.querySelector('#ai-send').click();"
            # 生成档的回复很长（mock 每 42ms 推一小段），**必须等够**：
            # 等短了会读到"消息还在流、onDone 还没跑"的中间态，看起来像落盘坏了。
            "  await new Promise(r => setTimeout(r, 6000));"
            "  const mem = DGM.ai.turnCount();"
            "  const saved = await DGM.ipc.invoke('conversation_load', { id: d.id });"
            "  const turns = (saved && saved.turns) || [];"
            "  await DGM.ai.ensureConversation(d.id, true);"
            "  await new Promise(r => setTimeout(r, 400));"
            "  const after = DGM.ai.turnCount();"
            "  const fresh = await DGM.state.newDoc('mermaid');"
            "  await new Promise(r => setTimeout(r, 400));"
            "  const other = DGM.ai.turnCount();"
            "  return JSON.stringify({"
            "    mem,"
            "    n: turns.length,"
            "    roles: turns.map(x => x.role),"
            "    model: (turns[1] || {}).model || '',"
            "    hasImage: JSON.stringify(turns).includes('data:image'),"
            "    after,"
            "    other,"
            "    freshOk: !!fresh"
            "  });"
            "})()"
        )
        log(f"会话持久化: {conv}")
        try:
            r = json.loads(conv or "{}")
            if (r.get("n") or 0) < 2:
                fails.append(f"一轮对话结束后没落盘（内存 {r.get('mem')} 条 / 磁盘读回 {r.get('n')} 条）")
            elif r.get("roles") != ["user", "assistant"]:
                fails.append(f"落盘的轮次角色不对：{r.get('roles')}")
            if not r.get("model"):
                fails.append("落盘的 assistant 轮次没带模型名（还原后无从展示出处）")
            if r.get("hasImage"):
                fails.append("会话里出现了 data:image —— 图片绝不能落盘")
            if r.get("after") != r.get("n"):
                fails.append(f"以磁盘为准重载后条数对不上：内存 {r.get('after')} / 磁盘 {r.get('n')}")
            if not r.get("freshOk"):
                fails.append("新开文档失败，无法验证会话按文档分开")
            elif r.get("other") != 0:
                fails.append(f"新文档不该带着上一份的会话（拿到 {r.get('other')} 条）")
        except Exception as e:
            log(f"（断言 27 解析失败：{e}）")
            fails.append("断言 27 拿不到结果（会话持久化链路可能整个没接上）")

        # ---- 断言 28：长期记忆（候选不生效 → 确认后才生效；前端不自己注入） ----
        # 三条最要紧的性质在这里钉住：
        #   ① 自动提取出来的候选是 `pending`，**不注入 prompt**（注入与否的语义由
        #      app-core::memory 的单测覆盖，这里管的是"它真的落在 pending 上"）；
        #   ② 关掉 `memory_auto` 后**不再发那次额外调用**（它是真实计费的）；
        #   ③ 前端**不得**自己往请求里塞记忆 —— 注入只该发生在 Rust 的 `ai_chat` 一处，
        #      前端再塞一份就是双重注入（mock 夹具 `[mem]` 回报这件事）。
        mem = ev(
            "(async () => {"
            "  const items = () => ((DGM.state.memory && DGM.state.memory.items) || []);"
            "  const bar = document.querySelector('#ai-memory-bar');"
            "  const out = {};"
            "  await DGM.state.memoryClear('all');"
            "  await DGM.state.patchSettings({ ai: { memory_enabled: true, memory_auto: true } });"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 250));"
            "  DGM.ai.clear();"
            "  await new Promise(r => setTimeout(r, 300));"
            "  const ta = document.querySelector('#ai-input');"
            "  const send = async (v) => {"
            "    ta.value = v;"
            "    ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "    document.querySelector('#ai-send').click();"
            "    await new Promise(r => setTimeout(r, 2200));"
            "  };"
            # ① 带 [remember] 的一轮 → 自动提取出一条 pending
            "  await send('[remember] 配色一律用暗色');"
            "  await new Promise(r => setTimeout(r, 800));"
            "  out.afterExtract = items().length;"
            "  out.pendingState = (items()[0] || {}).state || '';"
            "  out.barShown = !!bar && !bar.hidden;"
            # ② 关掉自动提取后再聊一轮 → 不该再添候选
            "  await DGM.state.patchSettings({ ai: { memory_auto: false } });"
            "  await send('[remember] 节点不要圆角');"
            "  await new Promise(r => setTimeout(r, 800));"
            "  out.afterAutoOff = items().length;"
            "  await DGM.state.patchSettings({ ai: { memory_auto: true } });"
            # ③ 前端不得自己注入记忆
            "  await send('[mem] 顺便画一张');"
            "  const txt = document.querySelector('#ai-stream').textContent || '';"
            "  out.clientInjected = txt.includes('客户端注入了记忆：是');"
            # ④ 确认那条候选 → confirmed，提示条消失
            "  const first = items().filter(x => x.state === 'pending')[0];"
            "  if (first) await DGM.state.memorySave({ ...first, state: 'confirmed' });"
            "  out.confirmed = items().filter(x => x.state === 'confirmed').length;"
            "  out.stillPending = items().filter(x => x.state === 'pending').length;"
            "  out.barHiddenAfterConfirm = !!bar && bar.hidden;"
            # ⑤ 停用后不计入注入（此处只验证开关落盘；注入过滤由单测覆盖）
            "  const conf = items().filter(x => x.state === 'confirmed')[0];"
            "  if (conf) await DGM.state.memorySave({ ...conf, enabled: false });"
            "  out.disabled = items().filter(x => x.enabled === false).length;"
            # ⑥ 清空
            "  await DGM.state.memoryClear('all');"
            "  out.afterClear = items().length;"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"长期记忆: {mem}")
        try:
            r = json.loads(mem or "{}")
            if r.get("afterExtract") != 1:
                fails.append(f"带 [remember] 的一轮没产出候选（拿到 {r.get('afterExtract')} 条）")
            if r.get("pendingState") != "pending":
                fails.append(f"自动候选不是 pending（拿到 {r.get('pendingState')!r}）—— 候选必须等用户确认")
            if not r.get("barShown"):
                fails.append("有待确认候选但提示条没出现（用户无从知道 AI 提议记了什么）")
            if r.get("afterAutoOff") != 1:
                fails.append(f"关掉自动提取后仍然新增候选（{r.get('afterAutoOff')} 条）—— 那是真实计费的调用")
            if r.get("clientInjected"):
                fails.append("前端自己往请求里塞了记忆 —— 注入只该在 Rust 一处，否则双重注入")
            if r.get("confirmed") != 1 or r.get("stillPending") != 0:
                fails.append(f"确认候选失败：confirmed={r.get('confirmed')} pending={r.get('stillPending')}")
            if not r.get("barHiddenAfterConfirm"):
                fails.append("候选确认后提示条仍在（会一直催用户）")
            if r.get("disabled") != 1:
                fails.append(f"停用没有落盘（enabled=false 的条目 {r.get('disabled')} 条）")
            if r.get("afterClear") != 0:
                fails.append(f"清空后仍有 {r.get('afterClear')} 条")
        except Exception as e:
            log(f"（断言 28 解析失败：{e}）")
            fails.append("断言 28 拿不到结果（长期记忆链路可能整个没接上）")

        # ---- 断言 29：受控工具循环（开关分流 + 工具活动行 + 最终正文可应用） ----
        # ① 关着时走 `ai_chat`（流式：气泡里出现 delta 帧）；
        # ② 开着时走 `ai_agent_run`：气泡里出现工具活动行（read_document / validate）、
        #    请求体里**不该**再逐字流式（非流式的特征是 delta 帧为 0）；
        # ③ 最终正文带合法代码块 —— 与 ai_chat 共用同一收尾（ai://done）。
        agent = ev(
            "(async () => {"
            "  const out = {};"
            # 等到不忙为止：上一轮的记忆提取调用也会占着 busy（断言 28 留下的状态），
            # 固定等待会被它拖爆 —— 2026-10-16 断言 29 的假失败就是这条。
            "  const waitIdle = async () => {"
            "    for (let i = 0; i < 40 && DGM.state.ui.aiBusy; i++) await new Promise(r => setTimeout(r, 150));"
            "  };"
            "  const ta = document.querySelector('#ai-input');"
            "  const send = async (v) => {"
            "    ta.value = v;"
            "    ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "    document.querySelector('#ai-send').click();"
            "    await new Promise(r => setTimeout(r, 150));"
            "    await waitIdle();"
            "    await new Promise(r => setTimeout(r, 300));"
            "  };"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 250));"
            # 记忆提取（memory_auto）会额外发一轮流式调用，混进 delta 计数 —— 这里关掉
            "  await DGM.state.patchSettings({ ai: { memory_auto: false, tools_enabled: false } });"
            "  DGM.ai.clear();"
            "  await waitIdle();"
            "  await new Promise(r => setTimeout(r, 300));"
            # ① 开关关：流式（delta 帧数 > 0 是 mock 流式的直接证据）
            "  let deltas = 0;"
            "  const onDelta = () => deltas++;"
            "  const off1 = DGM.ipc.on('ai://delta', onDelta);"
            "  await send('[agent] 画一张');"
            "  out.offDeltas = deltas;"
            "  off1();"
            # ② 开关开：工具活动行出现、非流式
            "  deltas = 0;"
            "  let agentEvents = 0;"
            "  const off2 = DGM.ipc.on('ai://delta', onDelta);"
            "  const off3 = DGM.ipc.on('ai://agent', () => agentEvents++);"
            "  await DGM.state.patchSettings({ ai: { tools_enabled: true } });"
            "  out.setAfter = (DGM.state.settings.ai || {}).tools_enabled;"
            "  await send('[agent] 再画一张');"
            "  out.onDeltas = deltas;"
            "  out.agentEvents = agentEvents;"
            "  off2();"
            "  off3();"
            "  const steps = [...document.querySelectorAll('#ai-stream .agent-step b')].map(x => x.textContent);"
            "  out.steps = steps;"
            "  const stream = document.querySelector('#ai-stream');"
            "  out.hasCode = (stream.textContent || '').includes('flowchart TD');"
            "  await DGM.state.patchSettings({ ai: { tools_enabled: false, memory_auto: true } });"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"工具循环: {agent}")
        try:
            r = json.loads(agent or "{}")
            if (r.get("offDeltas") or 0) <= 0:
                fails.append("开关关着时没有流式帧 —— ai_chat 的流式路径被误伤")
            if not r.get("setAfter"):
                fails.append("patchSettings 没能把 tools_enabled 打开（设置链路有问题）")
            if (r.get("agentEvents") or 0) < 2:
                fails.append(f"ai://agent 事件只有 {r.get('agentEvents')} 条 —— 前端没收到工具活动（ai_agent_run 可能没被调用）")
            if (r.get("onDeltas") or 0) != 0:
                fails.append(f"开关开着时仍出现了 {r.get('onDeltas')} 帧流式 —— 应走非流式的 ai_agent_run")
            steps = r.get("steps") or []
            if "read_document" not in steps or "validate" not in steps:
                fails.append(f"工具活动行缺失：{steps}（应有 read_document 与 validate）")
            if not r.get("hasCode"):
                fails.append("工具循环的最终正文里没有代码块 —— 收尾没有走到 ai://done 的渲染路径")
        except Exception as e:
            log(f"（断言 29 解析失败：{e}）")
            fails.append("断言 29 拿不到结果（工具循环链路可能整个没接上）")

        # ---- 断言 30：PNG 导出在含 <br> 的标签上不炸，且**不是一张空白图** ----
        # 2026-10-16 用户真机报「位图栅格化失败」：mermaid 的 htmlLabels 把标签里的
        # `<br>` 以未闭合 HTML 写进 <foreignObject>，导出时按 image/svg+xml 严格解析
        # 直接 parsererror。修复是优先克隆**活着的 DOM 节点**（XMLSerializer 必然良构）。
        # 2026-10-19 用户又报「导出的图是空白」：两个成因都在这里钉住 ——
        #   ① 位图**没铺底色**（透明底 + 暗色主题的浅色笔画 = 白色看图器里几乎一片空白）；
        #   ② 画布尺寸越过 Chromium 上限（面积 2^28 / 单边 65535）后 drawImage 静默不画。
        # 所以断言不只"出得来"，还要"角上是实心的"+"确实画了东西"。
        png = ev(
            "(async () => {"
            "  const d = DGM.state.activeDoc();"
            "  if (!d) return JSON.stringify({fail:'no doc'});"
            "  const prev = d.body;"
            "  await DGM.state.setBody(d.id, 'flowchart TD\\n    A[\"AT&T <br>换行\"] --> B[结束]');"
            "  DGM.preview.render();"
            "  await new Promise(r => setTimeout(r, 2600));"
            "  const out = {};"
            "  try {"
            "    const png = await DGM.preview.pngDataUrl();"
            "    out.png = 'ok:len=' + png.url.length + '|scale=' + png.scale;"
            "    const img = await new Promise((res, rej) => {"
            "      const n = new Image(); n.onload = () => res(n); n.onerror = () => rej(new Error('decode')); n.src = png.url;"
            "    });"
            "    const c = document.createElement('canvas');"
            "    c.width = img.width; c.height = img.height;"
            "    const x = c.getContext('2d');"
            "    x.drawImage(img, 0, 0);"
            "    const id = x.getImageData(0, 0, c.width, c.height).data;"
            "    out.corner = id[3];"
            "    let content = 0;"
            "    for (let i = 0; i < id.length; i += 4) {"
            "      if (Math.abs(id[i] - id[0]) + Math.abs(id[i+1] - id[1]) + Math.abs(id[i+2] - id[2]) > 24) content++;"
            "    }"
            "    out.content = content;"
            "    out.px = c.width * c.height;"
            "  } catch (e) { out.png = 'fail: ' + ((e && e.message) || e); }"
            "  await DGM.state.setBody(d.id, prev);"
            "  DGM.preview.render();"
            "  await new Promise(r => setTimeout(r, 800));"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"PNG导出br回归: {png}")
        try:
            r = json.loads(png or "{}")
            if not str(r.get("png", "")).startswith("ok:"):
                fails.append(f"含 <br> 标签的图导出 PNG 失败：{r.get('png')}（foreignObject 的未闭合 HTML 又把 XML 解析炸了）")
            elif r.get("corner") != 255:
                fails.append(f"导出的 PNG 是透明的（角上 alpha={r.get('corner')}）—— 暗色主题下就是一张空白图")
            elif (r.get("content") or 0) < 100:
                fails.append(f"导出的 PNG 里没有内容（非底色像素 {r.get('content')} 个 / 共 {r.get('px')}）")
        except Exception as e:
            log(f"（断言 30 解析失败：{e}）")
            fails.append("断言 30 拿不到结果（PNG 导出链路可能整个没接上）")

        # ---- 断言 31：被输出上限截断的正文必须说出来 ----
        # 2026-10-18 用户真机实录：让 AI 按业务优化样式，界面走到「5906 tok」就没了下文，
        # 正文切在 `classDef device fill:#D` 半句上，**没有任何提示**。查线上 `ai_usage`：
        # status=ok / finish_reason=length / completion=4096（其中 2866 是思考）—— 上游说清
        # "我撞上限了"，网关也原样转发了，是客户端整包丢掉了 `finish_reason`。
        # 这条断言钉住：有正文但流不是正常收尾时，界面必须给一句说明。
        # mock 夹具见 ipc.js `_aiChat` 的 `[cut]` 分支（正文半句 + finish:"length"）。
        # 正文气泡取**最后一条**（前面的断言在同一个 AI 流里也留过气泡，取第一条会看错对象）。
        cut = ev(
            "(async () => {"
            "  const before = DGM.state.usage.completion;"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 150));"
            "  const ta = document.querySelector('#ai-input');"
            "  ta.value = '[cut] 帮我根据业务优化样式、图标';"
            "  ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "  document.querySelector('#ai-send').click();"
            "  await new Promise(r => setTimeout(r, 2200));"
            "  const s = document.querySelector('#ai-stream');"
            "  const notice = s.querySelector('.bubble.notice');"
            "  const bodies = s.querySelectorAll('.bubble[data-req]:not(.notice)');"
            "  const body = bodies[bodies.length - 1];"
            "  return JSON.stringify({"
            "    text: body ? body.textContent.slice(-80) : '',"
            "    notice: notice ? notice.textContent : '',"
            "    tokens: DGM.state.usage.completion - before"
            "  });"
            "})()"
        )
        log(f"被输出上限截断: {cut}")
        try:
            c = json.loads(cut or "{}")
            if "classDef device" not in (c.get("text") or ""):
                fails.append(f"截断那轮的正文没落到气泡里：{c.get('text')!r}")
            if not c.get("notice"):
                fails.append("正文被截断了，界面一个字都没说（用户报的 bug 原形）")
            elif "输出上限" not in c.get("notice", ""):
                fails.append(f"截断说明没点明是输出上限：{c.get('notice')}")
            if not (c.get("tokens") or 0) > 0:
                fails.append(f"截断这一轮的用量没记上：{c.get('tokens')}")
        except Exception as e:
            log(f"（断言 31 解析失败：{e}）")
            fails.append("断言 31 拿不到结果（截断提示链路没接上）")

        # ---- 断言 32：思考块能折叠 / 展开，且用户的选择不被重排冲掉 ----
        # 3.2.0 起思考原文会显示，但**收尾时被整块丢掉**：有正文的那一轮，用户事后
        # 再也读不到推理过程（那是花了 token 换来的）。这条钉四件事：
        #   ① 有正文的收尾**自动收起**（要读的是正文），但原文仍在 DOM 里、可展开；
        #   ② 点摘要行展开（原文可读）、再按 Enter 收起；
        #   ③ 用户点过之后，整栏重排（切页签/切文档）不再改他的选择；
        #   ④ 没有正文的那一轮**默认展开** —— 推理是那一轮唯一的产出。
        # mock 夹具 `[thinktext]` 复现"先思考、后正文"的真机次序（见 ipc.js）。
        collapse = ev(
            "(async () => {"
            "  const out = {};"
            "  const waitIdle = async () => {"
            "    for (let i = 0; i < 40 && DGM.state.ui.aiBusy; i++) await new Promise(r => setTimeout(r, 150));"
            "  };"
            "  const rows = () => [...document.querySelectorAll('#ai-stream .think[role=\"button\"]')];"
            "  const row = () => rows()[rows().length - 1] || null;"
            "  const snap = () => {"
            "    const r = row();"
            "    const b = r ? r.nextElementSibling : null;"  # 原文块就是摘要行的下一个兄弟
            "    const isBody = !!(b && b.classList.contains('think-body'));"
            "    return {"
            "      expanded: r ? r.getAttribute('aria-expanded') : 'no-row',"
            "      hidden: isBody ? b.hidden : 'no-body',"
            "      chars: isBody ? (b.textContent || '').length : 0"
            "    };"
            "  };"
            "  await DGM.state.patchSettings({ ai: { memory_auto: false, tools_enabled: false } });"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  DGM.ai.clear();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const ta = document.querySelector('#ai-input');"
            "  const send = async (v) => {"
            "    ta.value = v;"
            "    ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "    document.querySelector('#ai-send').click();"
            "    await new Promise(r => setTimeout(r, 150));"
            "    await waitIdle();"
            "    await new Promise(r => setTimeout(r, 300));"
            "  };"
            # ① 先思考、后正文 → 收尾自动收起，但原文还在
            "  await send('[thinktext] 把配色改成暗色');"
            "  out.afterDone = snap();"
            "  out.label = row() ? row().textContent.trim() : '';"
            # ② 点开 → 原文可读；键盘 Enter 收起
            "  row().click();"
            "  await new Promise(r => setTimeout(r, 80));"
            "  out.opened = snap();"
            # ③ 整栏重排（focus 会 render）不该改用户的选择
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 150));"
            "  out.afterRerender = snap();"
            "  row().dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));"
            "  await new Promise(r => setTimeout(r, 80));"
            "  out.closedByKey = snap();"
            # ④ 没有正文的那一轮：默认展开
            "  await send('[think] 只看不画');"
            "  out.noText = snap();"
            "  await DGM.state.patchSettings({ ai: { memory_auto: true } });"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"思考块折叠: {collapse}")
        try:
            r = json.loads(collapse or "{}")
            after, opened, rerender, closed, no_text = (
                r.get("afterDone") or {},
                r.get("opened") or {},
                r.get("afterRerender") or {},
                r.get("closedByKey") or {},
                r.get("noText") or {},
            )
            if after.get("expanded") != "false":
                fails.append(f"有正文的收尾没有自动收起思考块（aria-expanded={after.get('expanded')}）")
            if after.get("chars") in (0, None):
                fails.append(f"收尾后思考原文被丢掉了（{after.get('chars')} 字）—— 用户再也读不到推理过程")
            elif after.get("hidden") is not True:
                fails.append(f"收起状态的原文块没藏起来（hidden={after.get('hidden')}）")
            if opened.get("expanded") != "true":
                fails.append(f"点摘要行没能展开（aria-expanded={opened.get('expanded')}）")
            elif opened.get("hidden") is not False:
                fails.append(f"展开后原文块仍然藏着（hidden={opened.get('hidden')}）")
            if not (opened.get("chars") or 0) > 0:
                fails.append("展开后没读到思考原文")
            if rerender.get("expanded") != "true":
                fails.append(f"整栏重排把用户的展开状态冲掉了（aria-expanded={rerender.get('expanded')}）")
            if closed.get("expanded") != "false" or closed.get("hidden") is not True:
                fails.append(f"键盘 Enter 没能收起（aria-expanded={closed.get('expanded')} / hidden={closed.get('hidden')}）")
            if no_text.get("expanded") != "true":
                fails.append(f"没有正文的那一轮思考块该默认展开（aria-expanded={no_text.get('expanded')}）")
        except Exception as e:
            log(f"（断言 32 解析失败：{e}）")
            fails.append("断言 32 拿不到结果（思考块折叠链路可能整个没接上）")

        # ---- 断言 33：模型的「空闲超时」存得下、读得回、留空即自动 ----
        # BYOK 直连的对面不发心跳，而本地 Ollama 冷启动加载权重常 >90s 才吐第一个字节 ——
        # 这一格就是让用户按模型把"空闲多久算死"调开（Rust 侧 `ai::provider::idle_timeout_for`：
        # 留空 = ollama 300s / 其它 90s，填了钳到 15–1800）。
        # 钉的是**设置这条链路**：填 45 → 保存 → 重开还是 45；清空 → 保存 → 重开是空（null）。
        idle = ev(
            "(async () => {"
            "  const open = async () => { DGM.dialogs.settings('ai'); await new Promise(r => setTimeout(r, 200)); };"
            "  const box = () => { const ps = document.querySelectorAll('.ai-prov [data-pidle]');"
            "    return ps.length ? ps[ps.length - 1] : null; };"
            "  const put = (v) => { const b = box(); if (!b) return 'missing'; b.value = v; return b.value; };"
            "  const save = async () => { [...document.querySelectorAll('[data-act]')].find(b => b.dataset.act === 'save').click();"
            "    await new Promise(r => setTimeout(r, 260)); };"
            "  const stored = () => { const ps = DGM.state.settings.ai.providers || [];"
            "    return ps.length ? (ps[ps.length - 1].idle_timeout_s === undefined ? 'undefined' : ps[ps.length - 1].idle_timeout_s) : 'no-provider'; };"
            "  await open();"
            "  const initial = put('45');"
            "  await save();"
            "  const afterSave = stored();"
            "  await open();"
            "  const savedShown = box() ? box().value : 'missing';"
            "  put('');"
            "  await save();"
            "  const afterClear = stored();"
            "  await open();"
            "  const clearedShown = box() ? box().value : 'missing';"
            "  DGM.dialogs.close();"
            "  await new Promise(r => setTimeout(r, 120));"
            "  return JSON.stringify({ initial, afterSave, savedShown, afterClear, clearedShown });"
            "})()"
        )
        log(f"空闲超时字段: {idle}")
        try:
            r = json.loads(idle or "{}")
            if r.get("afterSave") != 45:
                fails.append(f"填了 45 保存后没落到 settings（idle_timeout_s={r.get('afterSave')!r}）")
            if r.get("savedShown") != "45":
                fails.append(f"重开设置后那一格没回显 45（{r.get('savedShown')!r}）")
            if r.get("afterClear") not in (None, "undefined"):
                fails.append(f"清空后应落成 null（留空 = 自动），实际 {r.get('afterClear')!r}")
            if r.get("clearedShown") != "":
                fails.append(f"清空保存后那一格不是空的（{r.get('clearedShown')!r}）")
        except Exception as e:
            log(f"（断言 33 解析失败：{e}）")
            fails.append("断言 33 拿不到结果（空闲超时那一格没接上）")

        # ---- 断言 34：思考原文随会话落盘，下次启动能加载回来 ----
        # 3.5.3 起思考块可折叠，但推理只活在内存里 —— 重启后还原的轮次连块都没有，
        # "随时点开重读"就成了空话（而推理是真实计费的产出）。这条钉四件事：
        #   ① 有正文的那一轮，思考原文真的写进了磁盘（`conversation_load` 读回来带着它）；
        #   ② **只有思考、没有正文**的那一轮也会落盘（推理是那一轮唯一的产出）；
        #   ③ 以磁盘为准重载后，思考块在界面上重新出现（渲染路径真的接上了）；
        #   ④ 界面条数与磁盘条数一致（`persistConversation` / `turnsFor` 共用同一判据）。
        persist_think = ev(
            "(async () => {"
            "  const out = {};"
            "  const waitIdle = async () => {"
            "    for (let i = 0; i < 40 && DGM.state.ui.aiBusy; i++) await new Promise(r => setTimeout(r, 150));"
            "  };"
            "  await DGM.state.patchSettings({ ai: { memory_auto: false, tools_enabled: false } });"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 200));"
            "  DGM.ai.clear();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  const d = DGM.state.activeDoc();"
            "  if (!d) return 'no-doc';"
            "  const ta = document.querySelector('#ai-input');"
            "  const send = async (v) => {"
            "    ta.value = v;"
            "    ta.dispatchEvent(new Event('input', { bubbles: true }));"
            "    document.querySelector('#ai-send').click();"
            "    await new Promise(r => setTimeout(r, 150));"
            "    await waitIdle();"
            "    await new Promise(r => setTimeout(r, 300));"
            "  };"
            "  await send('[thinktext] 把配色改成暗色');"  # 先思考、后正文
            "  await send('[think] 只看不画');"  # 只有思考、没有正文
            "  const saved = await DGM.ipc.invoke('conversation_load', { id: d.id });"
            "  const turns = (saved && saved.turns) || [];"
            "  const bots = turns.filter(t => t.role === 'assistant');"
            "  out.n = turns.length;"
            "  out.bots = bots.length;"
            "  out.withThink = bots.filter(t => (t.thinking || '').includes('先读一遍这张图')).length;"
            "  out.thinkOnly = bots.filter(t => !(t.text || '').trim() && (t.thinking || '').trim()).length;"
            "  out.memTurns = DGM.ai.turnCount();"
            "  out.memWithThink = DGM.ai.turnsFor().filter(t => (t.thinking || '').trim()).length;"
            "  await DGM.ai.ensureConversation(d.id, true);"  # 以磁盘为准重载
            "  await new Promise(r => setTimeout(r, 400));"
            "  out.afterTurns = DGM.ai.turnCount();"
            "  out.restoredRows = document.querySelectorAll('#ai-stream .think[role=\"button\"]').length;"
            "  out.restoredBodies = [...document.querySelectorAll('#ai-stream .think-body')]"
            "    .filter(b => (b.textContent || '').includes('先读一遍这张图')).length;"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"思考原文持久化: {persist_think}")
        try:
            r = json.loads(persist_think or "{}")
            if (r.get("withThink") or 0) < 2:
                fails.append(f"落盘的轮次没带上思考原文（只有 {r.get('withThink')} 条带）")
            if (r.get("thinkOnly") or 0) < 1:
                fails.append("只有思考、没有正文的那一轮没落盘 —— 推理是那一轮唯一的产出")
            if r.get("memTurns") != r.get("n"):
                fails.append(f"界面条数与落盘条数对不上：内存 {r.get('memTurns')} / 磁盘 {r.get('n')}")
            if (r.get("memWithThink") or 0) < 2:
                fails.append(f"turnsFor 没把思考原文带给（历史会话）对话框：{r.get('memWithThink')} 条带")
            if r.get("afterTurns") != r.get("n"):
                fails.append(f"以磁盘为准重载后条数对不上：{r.get('afterTurns')} / {r.get('n')}")
            if (r.get("restoredRows") or 0) < 2:
                fails.append(f"重载后思考块没回来（界面上只有 {r.get('restoredRows')} 个折叠块）")
            if (r.get("restoredBodies") or 0) < 2:
                fails.append(f"重载后思考原文没渲染出来（{r.get('restoredBodies')} 块带原文）")
        except Exception as e:
            log(f"（断言 34 解析失败：{e}）")
            fails.append("断言 34 拿不到结果（思考原文的落盘/加载链路可能没接上）")

        # ---- 断言 35：欢迎页最近 5 条 +「更多」→ 文件打开历史 ----
        # 用户 2026-10-18 提的两件事：
        #   ① 欢迎页的「最近」只留 5 条，并多一个「更多」按钮，点开**文件打开历史**窗口；
        #   ② 文件菜单「最近打开文件 → 更多」以前打开的是 **AI 会话历史**（`dialogs.history`），
        #      与"最近文件"四个字对不上 —— 必须开同一个文件历史窗口。
        # 这条还钉住：窗口里点一行**真的打开文件**（走 `DGM.shell.openPath`，与欢迎页/侧栏同一入口）。
        recent = ev(
            "(async () => {"
            "  const out = {};"
            "  const seed = Array.from({ length: 7 }, (_, i) => ({"
            "    path: 'E:/tmp/probe-recent-' + (i + 1) + '.mmd',"
            "    name: 'probe-recent-' + (i + 1) + '.mmd',"
            "    format: 'mermaid',"
            "    opened_at: Date.now() - i * 60000"
            "  }));"
            "  const before = (DGM.state.settings.recent || []).slice();"
            "  await DGM.state.patchSettings({ recent: seed });"
            "  out.seeded = (DGM.state.settings.recent || []).length;"
            "  for (const doc of [...DGM.state.docs]) await DGM.state.closeDoc(doc.id);"  # 无文档 = 欢迎页
            "  await new Promise(r => setTimeout(r, 400));"
            "  const w = document.querySelector('#welcome');"
            "  out.welcomeShown = !!w && !w.hidden;"
            "  out.rowCount = w ? w.querySelectorAll('[data-recent-i]').length : 0;"
            "  const more = document.querySelector('#w-recent-more');"
            "  out.hasMore = !!more;"
            "  more.click();"
            "  await new Promise(r => setTimeout(r, 150));"
            "  const dlg = document.querySelector('#dialog');"
            "  out.title = ((dlg && dlg.querySelector('h2')) || {}).textContent || '';"
            "  out.rows = dlg ? dlg.querySelectorAll('#recent-rows .hist-row').length : 0;"
            "  const f = document.querySelector('#recent-filter');"
            "  out.hasFilter = !!f;"
            "  f.value = 'probe-recent-3';"
            "  f.dispatchEvent(new Event('input', { bubbles: true }));"
            "  await new Promise(r => setTimeout(r, 100));"
            "  const kept = dlg.querySelectorAll('#recent-rows .hist-row');"
            "  out.filtered = kept.length;"
            "  out.filterKeepsFocus = document.activeElement === f;"
            "  kept[0].click();"
            "  await new Promise(r => setTimeout(r, 600));"
            "  out.openedPath = ((DGM.state.docs.find(x => x.path === 'E:/tmp/probe-recent-3.mmd')) || {}).path || '';"
            "  out.dialogClosed = document.querySelector('#overlay-dialog').hidden;"
            "  DGM.shell.runCommand('file.recent');"  # 菜单「更多」走的就是这条命令
            "  await new Promise(r => setTimeout(r, 200));"
            "  const dlg2 = document.querySelector('#dialog');"
            "  out.cmdTitle = ((dlg2 && dlg2.querySelector('h2')) || {}).textContent || '';"
            "  out.aiTitle = DGM.i18n.t('dlg.history.title');"
            "  DGM.dialogs.close();"
            "  await DGM.state.patchSettings({ recent: before });"
            "  await DGM.state.newDoc('mermaid');"  # 收尾留一份文档（后面的截图不该拍到欢迎页）
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"最近文件 / 打开历史窗口: {recent}")
        try:
            r = json.loads(recent or "{}")
            if r.get("seeded") != 7:
                fails.append(f"recent 没按预期落成 7 条（拿到 {r.get('seeded')}）—— 后面的断言不可信")
            if not r.get("welcomeShown"):
                fails.append("关掉所有文档后欢迎页没显示出来")
            if r.get("rowCount") != 5:
                fails.append(f"欢迎页「最近」应只列 5 条（拿到 {r.get('rowCount')}）")
            if not r.get("hasMore"):
                fails.append("欢迎页「最近」没有「更多」按钮")
            if r.get("title") != "文件打开历史":
                fails.append(f"「更多」打开的窗口标题不是「文件打开历史」：{r.get('title')!r}")
            if r.get("rows") != 7:
                fails.append(f"文件打开历史窗口没列出全部 7 条（拿到 {r.get('rows')}）")
            if not r.get("hasFilter") or r.get("filtered") != 1:
                fails.append(f"过滤框没起作用（过滤后 {r.get('filtered')} 条）")
            if not r.get("filterKeepsFocus"):
                fails.append("过滤时输入框丢了焦点（列表重绘把输入框也重画了？）")
            if r.get("openedPath") != "E:/tmp/probe-recent-3.mmd":
                fails.append(f"点窗口里的一行没打开那份文件（拿到 {r.get('openedPath')!r}）")
            if not r.get("dialogClosed"):
                fails.append("点了行之后窗口没关")
            if not r.get("cmdTitle") or r.get("cmdTitle") == r.get("aiTitle"):
                fails.append(f"菜单里的「更多」仍然打开 AI 会话历史（标题 {r.get('cmdTitle')!r}）")
            elif r.get("cmdTitle") != "文件打开历史":
                fails.append(f"菜单里的「更多」没打开文件打开历史窗口：{r.get('cmdTitle')!r}")
        except Exception as e:
            log(f"（断言 35 解析失败：{e}）")
            fails.append("断言 35 拿不到结果（欢迎页/最近文件链路可能没接上）")

        # ---- 断言 36：对话历史 →「全部」（文档 / 草稿 / 已失联 三种归属 + 动作） ----
        # 按原型 `AI会话找回原型.html` 第 2 屏：两个页签、搜索、汇总、三种徽章、
        # 打开/恢复、⋯（导出 Markdown / 删除）、清理已失联。
        hist = ev(
            "(async () => {"
            "  const sleep = (ms) => new Promise(r => setTimeout(r, ms));"
            "  const q = (sel) => document.querySelector(sel);"
            "  const qa = (sel) => [...document.querySelectorAll(sel)];"
            "  const out = {};"
            "  await DGM.dialogs.history();"
            "  await sleep(350);"
            "  out.defaultTab = (q('#dialog .seg button.on') || {}).textContent;"
            "  qa('#dialog .seg button').find(b => (b.textContent||'').includes('全部')).click();"
            "  await sleep(450);"
            "  out.rows = qa('#hist-all-list .n-row').length;"
            "  out.badges = qa('#hist-all-list .badge').map(b => (b.className||'').replace('badge','').trim());"
            "  out.summary = (q('#hist-sum') || {}).textContent || '';"
            "  out.searchPh = (q('#hist-q') || {}).placeholder || '';"
            "  out.hasPrune = !!(q('#hist-sum a[data-act=prune]'));"
            "  out.primary = qa('#hist-all-list .n-row [data-act^=open]').map(b => b.textContent);"
            # 恢复按钮的文字必须只占一行：Range.getClientRects() 数出来就是真实行数
            "  const rb = qa('#hist-all-list .n-row [data-act^=open]')[0];"
            "  if (rb && rb.firstChild) {"
            "    const rg = document.createRange();"
            "    rg.selectNodeContents(rb);"
            "    out.primaryLines = rg.getClientRects().length;"
            "    out.primaryBtnW = Math.round(rb.getBoundingClientRect().width);"
            "  }"
            # 「更多操作」必须完整可见：裁剪 + elementFromPoint 两条都要过（它曾被 .n-list 的 overflow:hidden 裁掉）
            "  const actEl = qa('#hist-all-list .n-row .act')[0];"
            "  const mbtn = actEl ? actEl.querySelector('[data-act^=more]') : null;"
            "  if (mbtn) {"
            "    const mr = mbtn.getBoundingClientRect();"
            "    const lr = q('#hist-all-list').getBoundingClientRect();"
            "    const hit = document.elementFromPoint(mr.left + mr.width / 2, mr.top + mr.height / 2);"
            "    out.moreVisible = hit === mbtn || mbtn.contains(hit);"
            "    out.moreClipped = mr.right > lr.right - 1 || mr.left < lr.left;"
            "    out.actW = Math.round(actEl.getBoundingClientRect().width);"
            "  }"
            # 搜索：按首问命中
            "  const inp = q('#hist-q');"
            "  inp.value = '支付';"
            "  inp.dispatchEvent(new Event('input', { bubbles: true }));"
            "  await sleep(200);"
            "  out.searchRows = qa('#hist-all-list .n-row').length;"
            "  inp.value = '';"
            "  inp.dispatchEvent(new Event('input', { bubbles: true }));"
            "  await sleep(200);"
            # ⋯：三个动作（文档行有「在文件夹显示」）
            "  const moreBtns = qa('#hist-all-list .n-row [data-act^=more]');"
            "  moreBtns[0].click();"
            "  await sleep(250);"
            "  const pop = q('.pop:not([hidden])');"
            "  out.moreItems = pop ? [...pop.querySelectorAll('.pop-row .lbl')].map(x => x.textContent) : [];"
            "  DGM.pop.hide();"
            # 打开/恢复：**点行本身**（不是右侧那颗按钮）也要打开 —— 文件打开历史那边
            # 整行就是按钮，用户也会这样点；只有小按钮生效等于"点了没反应"。
            "  const beforeDocs = DGM.state.docs.length;"
            "  out.beforeDocs = beforeDocs;"
            "  qa('#hist-all-list .n-row .nm')[0].click();"
            "  await sleep(600);"
            "  out.afterOpenDocs = DGM.state.docs.length;"
            "  out.dialogClosed = !q('#dialog') || !q('#dialog').innerHTML || q('#overlay-dialog').hidden;"
            # 删除：重开 → 全部 → ⋯ → 删除 → 确认
            "  await DGM.dialogs.history('all');"
            "  await sleep(450);"
            "  qa('#hist-all-list .n-row [data-act^=more]')[0].click();"
            "  await sleep(250);"
            "  const del = [...document.querySelectorAll('.pop:not([hidden]) .pop-row')].find(r => (r.textContent||'').includes('删除'));"
            "  if (del) del.click();"
            "  await sleep(300);"
            "  const yes = q('#dialog [data-act=yes]');"
            "  out.confirmShown = !!yes;"
            "  if (yes) yes.click();"
            "  await sleep(500);"
            "  out.rowsAfterDelete = qa('#hist-all-list .n-row').length;"
            "  out.summaryAfterDelete = (q('#hist-sum') || {}).textContent || '';"
            "  DGM.dialogs.close();"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"对话历史（全部）: {hist}")
        try:
            r = json.loads(hist or "{}")
            if not str(r.get("defaultTab") or "").startswith("本文档"):
                fails.append(f"历史对话框默认没停在「本文档」：{r.get('defaultTab')!r}")
            if r.get("rows") != 3:
                fails.append(f"「全部」应列出 3 段（文档/草稿/已失联），拿到 {r.get('rows')}")
            b = r.get("badges") or []
            for k in ("doc", "draft", "orphan"):
                if k not in b:
                    fails.append(f"列表缺少「{k}」徽章：{b}")
            if "共 3 段" not in (r.get("summary") or ""):
                fails.append(f"汇总行不对：{r.get('summary')!r}")
            if not r.get("hasPrune"):
                fails.append("「全部」顶栏缺少「清理 30 天前的已失联」")
            if r.get("searchRows") != 1:
                fails.append(f"搜索没按首条提问过滤（拿到 {r.get('searchRows')} 行）")
            if r.get("moreVisible") is False or r.get("moreClipped"):
                fails.append(
                    f"「更多操作」按钮被裁掉/点不到（act 宽 {r.get('actW')}px，clipped={r.get('moreClipped')}）"
                )
            if r.get("primaryLines") not in (None, 1):
                fails.append(f"「恢复」按钮的文字折行了（{r.get('primaryLines')} 行，宽 {r.get('primaryBtnW')}px）")
            if len(r.get("moreItems") or []) < 3:
                fails.append(f"⋯ 菜单缺动作：{r.get('moreItems')}")
            if r.get("afterOpenDocs") != (r.get("beforeDocs") or 0) + 1:
                fails.append(
                    f"点历史列表的行没有打开对应文档（{r.get('beforeDocs')} → {r.get('afterOpenDocs')} 个标签页）"
                )
            if not r.get("dialogClosed"):
                fails.append("打开/恢复之后对话框没关")
            if r.get("rowsAfterDelete") != 2:
                fails.append(f"删除后列表应剩 2 段，拿到 {r.get('rowsAfterDelete')}")
            elif "共 2 段" not in (r.get("summaryAfterDelete") or ""):
                fails.append(f"删除后汇总没刷新：{r.get('summaryAfterDelete')!r}")
        except Exception as e:
            log(f"（断言 36 解析失败：{e}）")
            fails.append("断言 36 拿不到结果（对话历史「全部」链路可能没接上）")

        # ---- 断言 37：toast 不许压住 AI 面板的输入区 ----
        # 用户报（2026-10-21）：保存文件时的提示贴在窗口右下角，正好盖住 AI 面板底部的
        # 输入框与发送键。toast 的右偏移必须让开整列 AI 面板（--ai-w），面板隐藏时退回 14px。
        # 这里直接量两个矩形：面板开着时 toast 与 .ai-composer 不得相交；面板收起时 toast 仍贴右缘。
        toast_geo = ev(
            "(async () => {"
            "  DGM.ai.focus('generate');"
            "  await new Promise(r => setTimeout(r, 400));"
            "  const mk = () => {"
            "    const n = document.querySelector('.toasts .toast:last-child');"
            "    if (!n) return null;"
            "    const c = document.querySelector('#ai-pane .ai-composer');"
            "    const tr = n.getBoundingClientRect(), cr = c.getBoundingClientRect();"
            "    return {"
            "      tr: [tr.left, tr.top, tr.right, tr.bottom],"
            "      cr: [cr.left, cr.top, cr.right, cr.bottom],"
            "      overlap: !(tr.right <= cr.left || tr.left >= cr.right || tr.bottom <= cr.top || tr.top >= cr.bottom)"
            "    };"
            "  };"
            "  DGM.toast({ icon: 'save', title: '保存', sub: 'E:/tmp/probe.mmd' });"
            "  await new Promise(r => setTimeout(r, 260));"
            "  const shown = mk();"
            "  document.querySelectorAll('.toasts .toast').forEach(n => n.remove());"
            "  await DGM.state.patchSettings({ panels: { ai: false } });"
            "  DGM.shell.render();"
            "  await new Promise(r => setTimeout(r, 400));"
            "  DGM.toast({ icon: 'save', title: '保存', sub: 'E:/tmp/probe.mmd' });"
            "  await new Promise(r => setTimeout(r, 260));"
            "  const hidden = mk();"
            "  document.querySelectorAll('.toasts .toast').forEach(n => n.remove());"
            "  await DGM.state.patchSettings({ panels: { ai: true } });"
            "  DGM.shell.render();"
            "  await new Promise(r => setTimeout(r, 250));"
            "  return JSON.stringify({ shown, hidden, vw: window.innerWidth });"
            "})()"
        )
        log(f"toast 与 AI 输入区: {toast_geo}")
        try:
            g = json.loads(toast_geo or "{}")
            shown, hidden, vw = g.get("shown"), g.get("hidden"), g.get("vw") or 0
            if not shown or not shown.get("cr") or shown["cr"][2] - shown["cr"][0] <= 0:
                fails.append(f"AI 面板没打开或输入区没有尺寸，断言 37 无依据：{toast_geo}")
            elif shown.get("overlap"):
                fails.append(
                    f"保存提示压住了 AI 输入区：toast {shown.get('tr')} 与 composer {shown.get('cr')} 相交"
                )
            if not hidden:
                fails.append("AI 面板收起后 toast 没出现（断言 37）")
            elif (hidden.get("tr") or [0, 0, 0, 0])[2] < vw - 30:
                fails.append(f"AI 面板收起后 toast 没有贴回右缘：right={hidden.get('tr', [0, 0])[2]}，窗宽 {vw}")
        except Exception as e:
            log(f"（断言 37 解析失败：{e}）")
            fails.append("断言 37 拿不到结果（toast 定位链路）")

        # 汇总启动期间的 console error / 异常
        for params in cdp.seen("Runtime.exceptionThrown"):
            d = params.get("exceptionDetails", {})
            txt = d.get("exception", {}).get("description") or d.get("text", "")
            errors.append("exception: " + txt[:400])
        for params in cdp.seen("Runtime.consoleAPICalled"):
            if params.get("type") in ("error",):
                parts = [str(a.get("value") or a.get("description") or "") for a in params.get("args", [])]
                errors.append("console.error: " + " ".join(parts)[:400])
        # boot 打点走 mock 的 console.log —— 抓出来确认 boot 走到哪
        boots = [
            "".join(str(a.get("value") or "") for a in p.get("args", []))
            for p in cdp.seen("Runtime.consoleAPICalled")
            if any("boot:" in str(a.get("value") or "") for a in p.get("args", []))
        ]

        log("")
        log(f"boot 打点: {boots if boots else '（没抓到 console 打点）'}")
        if errors:
            log("")
            log("── 页面错误（前 10 条）──")
            for e in errors[:10]:
                log("  " + e)
            if len(errors) > 10:
                log(f"  … 共 {len(errors)} 条")
            fails.append(f"页面有 {len(errors)} 条 console/异常错误")

        # ---- 截图留证 ----
        # 模型下拉（分组显示）—— 断言 20 结束时已经把它打开着
        shot("ui-probe-ai-models.png")
        # 再补两张对话框的（此时已登录 → 保存窗口；登出后 → 登录窗口），再截整窗
        ev("(async () => { await DGM.cloud.saveDoc(); await new Promise(r => setTimeout(r, 250)); return 1; })()")
        shot("ui-probe-cloud-save.png")
        ev("(async () => { DGM.dialogs.close(); await new Promise(r => setTimeout(r, 80)); return 1; })()")
        ev(
            "(async () => { await DGM.state.cloudLogout(); DGM.cloud.openLogin();"
            " await new Promise(r => setTimeout(r, 250)); return 1; })()"
        )
        shot("ui-probe-cloud-login.png")
        ev("(async () => { DGM.dialogs.close(); await new Promise(r => setTimeout(r, 80)); return 1; })()")
        shot("ui-probe.png")

        # ---- C3：引擎校验（真解析 → 真实行列）----
        # 关键：断言走**合并后的** state.issuesByDoc（问题面板真正读的那份），
        # 不是直接调 engineLint —— 否则测不出「同线被丢弃/列没生效」这类问题。
        # ① mermaid 少右括号：Rust 行扫描也会在同一行报「括号没有闭合」，
        #    合并策略要求**引擎那条覆盖它**，所以最终必须带 line=2 且 column>=1。
        # ② 合法 mermaid 不能有任何问题（不假红）。
        # ③ DOT 连续箭头：合并后必须报在第 2 行。
        def c3_issues(expr: str, label: str):
            raw = ev(expr)
            if not raw:
                fails.append(f"C3 {label}：拿不到结果（问题面板数据链可能没接上）")
                return None
            try:
                return json.loads(raw)
            except Exception:
                fails.append(f"C3 {label}：返回值不是 JSON：{str(raw)[:200]}")
                return None

        c3_mm = c3_issues(
            '(async () => {'
            ' const d = await DGM.state.newDoc("mermaid");'
            ' DGM.state.setBodyNow(d.id, "flowchart TD\\n  A[x --> B[y\\n");'
            ' await DGM.state.refreshDerived(d.id);'
            ' return JSON.stringify(DGM.state.issuesByDoc[d.id] || []);'
            '})()',
            "mermaid 已知错误（合并后）",
        )
        if c3_mm is not None:
            _hit = [i for i in c3_mm if i.get("line") == 2 and (i.get("column") or 0) >= 1]
            if not _hit:
                fails.append(f"C3 mermaid 合并后没带真实行列（引擎应覆盖同线的行扫描）：{c3_mm!r}")

        c3_ok = c3_issues(
            '(async () => {'
            ' const d = await DGM.state.newDoc("mermaid");'
            ' DGM.state.setBodyNow(d.id, "flowchart TD\\n  A[x] --> B[y]\\n");'
            ' await DGM.state.refreshDerived(d.id);'
            ' return JSON.stringify(DGM.state.issuesByDoc[d.id] || []);'
            '})()',
            "mermaid 合法文档（合并后）",
        )
        if c3_ok not in (None, []):
            fails.append(f"C3 mermaid 合法文档不应报问题（假红）：{c3_ok!r}")

        c3_dot = c3_issues(
            '(async () => {'
            ' const d = await DGM.state.newDoc("dot");'
            ' DGM.state.setBodyNow(d.id, "digraph G {\\n  a -> -> b\\n}");'
            ' await DGM.state.refreshDerived(d.id);'
            ' return JSON.stringify(DGM.state.issuesByDoc[d.id] || []);'
            '})()',
            "DOT 已知错误（合并后）",
        )
        if c3_dot is not None:
            if not any(i.get("line") == 2 for i in c3_dot):
                fails.append(f"C3 DOT 合并后没报出第 2 行：{c3_dot!r}")

        # ---- 大纲跳转：点文本大纲的行，光标要落到该元素在源码里的行列 ----
        # 语料：第 2 行 `  A[开始] --> B[结束]`，点「结束」应落在第 2 行该名字的起始列。
        c3_jump = c3_issues(
            '(async () => {'
            ' const d = await DGM.state.newDoc("mermaid");'
            ' const body = "flowchart TD\\n  A[开始] --> B[结束]\\n";'
            ' DGM.state.setBodyNow(d.id, body);'
            ' await DGM.state.refreshDerived(d.id);'
            ' await DGM.sidebar.openDocAt(d.id, 2, "结束");'
            ' await new Promise(r => setTimeout(r, 150));'
            ' const cols = (DGM.state.outlineByDoc && DGM.state.outlineByDoc[d.id]) || [];'
            ' return JSON.stringify({ caret: DGM.editor.caret(), groups: cols.length });'
            '})()',
            "大纲跳转",
        )
        if c3_jump is not None:
            _caret = (c3_jump or {}).get("caret") or {}
            _expect_col = "  A[开始] --> B[结束]".index("结束") + 1
            if _caret.get("line") != 2 or _caret.get("col") != _expect_col:
                fails.append(
                    f"大纲跳转没落到元素位置：期望 2:{_expect_col}，实际 "
                    f"{_caret.get('line')}:{_caret.get('col')}（{c3_jump!r}）"
                )

        # ---- AI 增强转换：校验层 / 对账层 / 入口门禁 ----
        # 这三块都是纯前端判定，不调模型就能测；模型那条链（回灌、止损）在下面单独验门禁。
        def enh_json(expr: str, label: str):
            raw = ev(expr)
            if not raw:
                fails.append(f"增强 {label}：拿不到结果")
                if errors:
                    log(f"  最近 eval/console 错误：{' | '.join(errors[-3:])[:800]}")
                return None
            try:
                return json.loads(raw)
            except Exception:
                fails.append(f"增强 {label}：返回值不是 JSON：{str(raw)[:200]}")
                return None

        # ① 校验层：真错误要带真实行列，合法文档不能假红
        v_bad = enh_json(
            '(async () => { const r = await DGM.validate.run("mermaid", "flowchart TD\\n  A[x --> B[y\\n");'
            ' return JSON.stringify(r); })()',
            "validate 错例",
        )
        if v_bad is not None:
            if v_bad.get("ok") or not v_bad.get("issues"):
                fails.append(f"增强 validate 应判失败：{v_bad!r}")
            else:
                _i = v_bad["issues"][0]
                if _i.get("line") != 2:
                    fails.append(f"增强 validate 行号不对：{_i!r}")
                if not _i.get("fingerprint"):
                    fails.append(f"增强 validate 缺 fingerprint（止损依赖它）：{_i!r}")

        v_ok = enh_json(
            '(async () => { const r = await DGM.validate.run("mermaid", "flowchart TD\\n  A[x] --> B[y]\\n");'
            ' return JSON.stringify(r); })()',
            "validate 合法例",
        )
        if v_ok is not None and (not v_ok.get("ok") or v_ok.get("degraded")):
            fails.append(f"增强 validate 合法文档应通过且未降级：{v_ok!r}")

        # ② 对账：DOT → DOT（文本目标 = A 段），少 1 个节点必须判 fail
        rc = enh_json(
            '(async () => { const r = await DGM.reconcile.run({'
            ' srcFormat: "dot", srcBody: "digraph G {\\n a -> b;\\n c;\\n}",'
            ' dstFormat: "dot", dstBody: "digraph G {\\n a -> b;\\n}" });'
            ' return JSON.stringify(r); })()',
            "reconcile A 段缺失",
        )
        if rc is not None and rc.get("judge") != "fail":
            fails.append(f"增强 reconcile 少节点应判 fail（A 段）：{rc!r}")

        # ③ 入口门禁：默认关时必须不给入口；打开后画布目标仍不给（AI 不产几何）
        # 用 try/catch 包一层：断言失败时要能看见**为什么**（否则只剩"拿不到结果"）
        gate_off = enh_json(
            '(async () => { try {'
            ' const d = DGM.state.activeDoc() || (await DGM.state.newDoc("mermaid"));'
            ' return JSON.stringify({ has: !!DGM.enhance, gate: DGM.enhance.eligible(d, "mermaid", true) });'
            ' } catch (e) { return JSON.stringify({ error: String((e && e.stack) || e) }); } })()',
            "门禁（默认关）",
        )
        if gate_off is not None:
            if gate_off.get("error"):
                fails.append(f"增强门禁（默认关）抛错：{gate_off['error'][:300]}")
            elif gate_off.get("gate", {}).get("ok"):
                fails.append(f"增强入口默认关却出现（应 why=disabled）：{gate_off!r}")

        gate_canvas = enh_json(
            '(async () => { try { await DGM.state.patchSettings({ ai: { enhance_enabled: true } });'
            ' const d = DGM.state.activeDoc() || (await DGM.state.newDoc("mermaid"));'
            ' return JSON.stringify({ gate: DGM.enhance.eligible(d, "drawio", true) });'
            ' } catch (e) { return JSON.stringify({ error: String((e && e.stack) || e) }); } })()',
            "门禁（画布目标）",
        )
        if gate_canvas is not None:
            if gate_canvas.get("error"):
                fails.append(f"增强门禁（画布目标）抛错：{gate_canvas['error'][:300]}")
            elif gate_canvas.get("gate", {}).get("ok"):
                fails.append(f"增强入口不该给画布目标（AI 不产几何）：{gate_canvas!r}")
            elif gate_canvas.get("gate", {}).get("why") not in ("canvas-target", "no-model"):
                fails.append(f"增强入口画布目标理由异常：{gate_canvas!r}")

        # ④ 失败落点：本地有确定性结果时，必须开**目标格式**标签页写本地结果，
        # 不能把目标格式正文写进源格式标签页（3.9.2 的缺陷）。
        # 用 mock 的 askOnce/validate/reconcile 强制「两轮同错」，不碰真实模型。
        fallback = enh_json(
            '(async () => {'
            ' const S = DGM.state;'
            ' const savedAsk = DGM.ai.askOnce;'
            ' const savedVal = DGM.validate.run;'
            ' const savedRec = DGM.reconcile.run;'
            ' const savedHas = S.hasModels;'
            ' const savedNotice = !!S.ai().enhance_notice_seen;'
            ' const made = [];'
            ' try {'
            '  await S.patchSettings({ ai: { enhance_enabled: true, enhance_notice_seen: true } });'
            '  S.hasModels = () => true;'
            '  const src = await S.newDoc("mermaid");'
            '  made.push(src.id);'
            '  await S.setBodyNow(src.id, "flowchart TD\\n  A[a] --> B[b]\\n");'
            '  const plan = { engine: "rust", text: "digraph G {\\n  a -> b;\\n}\\n", notes: ["测试有损"], error: "" };'
            '  DGM.ai.askOnce = async () => "```dot\\ndigraph G {\\n  a -> b;\\n  c;\\n}\\n```";'
            '  DGM.validate.run = async () => ({ ok: true, issues: [], degraded: false });'
            '  DGM.reconcile.run = async () => ({ judge: "fail", missingNodes: 1, missingEdges: 0, extraNodes: 0, extraEdges: 0, message: "少 1 个节点" });'
            '  const r = await DGM.enhance.run({ srcDoc: src, to: "dot", plan, notes: plan.notes, lossy: true });'
            '  const got = r && r.doc ? S.doc(r.doc.id) : null;'
            '  if (got) made.push(got.id);'
            '  const rec = (S.logs.convert || []).find((x) => x.kind === "ai-enhance");'
            '  return JSON.stringify({ hasDoc: !!(r && r.doc), reason: r && r.reason, format: got && got.format, body: got && got.body, expectFormat: "dot", expectBody: plan.text, rec: rec ? { kind: rec.kind, state: rec.state, calls: rec.calls, rounds: rec.rounds, fallback: rec.fallback, hasDocId: !!rec.docId } : null });'
            ' } catch (e) {'
            '  return JSON.stringify({ error: String((e && e.stack) || e) });'
            ' } finally {'
            '  DGM.ai.askOnce = savedAsk;'
            '  DGM.validate.run = savedVal;'
            '  DGM.reconcile.run = savedRec;'
            '  S.hasModels = savedHas;'
            '  await S.patchSettings({ ai: { enhance_enabled: false, enhance_notice_seen: savedNotice } });'
            '  for (const id of made) { try { await S.closeDoc(id); } catch (e) {} }'
            ' }'
            '})()',
            "失败回退",
        )
        if fallback is not None:
            if fallback.get("error"):
                fails.append(f"增强失败回退抛错：{fallback['error'][:300]}")
            elif not fallback.get("hasDoc"):
                fails.append(f"增强失败后没有本地结果标签页：{fallback!r}")
            else:
                if fallback.get("reason") != "same-error":
                    fails.append(f"增强同错两轮应提前止损，实际 reason={fallback.get('reason')!r}")
                if fallback.get("format") != fallback.get("expectFormat"):
                    fails.append(
                        f"增强失败回退格式错：期望 {fallback.get('expectFormat')}，"
                        f"实际 {fallback.get('format')}（{fallback!r}）"
                    )
                elif fallback.get("body") != fallback.get("expectBody"):
                    fails.append(
                        "增强失败回退正文不是本地确定性结果："
                        f"期望 {fallback.get('expectBody')!r}，实际 {fallback.get('body')!r}"
                    )
                else:
                    rec = fallback.get("rec")
                    if not rec:
                        fails.append("增强失败回退没有写转换记录")
                    elif rec.get("kind") != "ai-enhance":
                        fails.append(f"增强转换记录 kind 不对：{rec!r}")
                    elif rec.get("state") != "same-error" or rec.get("fallback") != "local":
                        fails.append(f"增强转换记录状态不对：{rec!r}")
                    elif rec.get("calls") != 2 or rec.get("rounds") != 1 or not rec.get("hasDocId"):
                        fails.append(f"增强转换记录计数/关联不对：{rec!r}")
                    else:
                        log("增强失败回退：目标格式标签页 + 本地确定性正文 + 转换记录 ✓")

        # 收尾：把开关还原，别把探针改过的设置留给后面（以及真机）
        ev('(async () => { await DGM.state.patchSettings({ ai: { enhance_enabled: false } }); return 1; })()')

        # ---- 断言 4c2（放最后跑）：mindmap / architecture 不能拿到顶层 layout（2026-11-08）----
        # mermaid 12 的 mindmap 只有在**用户没显式设 layout** 时才用自己的 `cose-bilkent`
        # （mindmap db 的 getData）。应用默认的 elk 一旦传进 initialize，就会被当成显式选择，
        # ELK 渲染器在脑图数据上直接抛 `Cannot read properties of null (reading 're')`。
        # 这条钉住真实预览链路：脑图的 initialize 配置里不能有 layout，且顶栏/状态栏没有
        # 布局入口；切回 flowchart 后 layout 必须回来（不能把整条布局链路一起关掉）。
        # 放在所有交互断言之后：它会新建/关闭一个文档，别让随后触发的防抖渲染干扰别处。
        mm = ev(
            "(async () => {"
            "  const out = {};"
            "  const mm0 = window.mermaid;"
            "  if (!mm0) return JSON.stringify({ noMermaid: true });"
            "  const rawInit = mm0.initialize;"
            "  const cfg = [];"
            "  mm0.initialize = (c) => { cfg.push(c); return rawInit.call(mm0, c); };"
            "  try {"
            "    const d = await DGM.state.newDoc('mermaid');"
            "    await DGM.state.activateDoc(d.id);"
            "    DGM.editor.loadActive();"
            "    await DGM.state.setBodyNow(d.id, 'mindmap\\n  root((R))\\n    A\\n    B\\n');"
            "    cfg.length = 0;"
            "    await DGM.preview.render();"
            "    const st1 = document.querySelector('#canvas-stage');"
            "    const svg1 = st1 && st1.querySelector('svg');"
            "    out.mm = {"
            "      detected: DGM.state.isMindmapDoc(DGM.state.doc(d.id)),"
            "      svg: !!svg1,"
            "      nodes: svg1 ? svg1.querySelectorAll('.mindmap-node').length : 0,"
            "      err: !!(st1 && st1.querySelector('.preview-error')),"
            "      hasLayout: cfg.length ? Object.prototype.hasOwnProperty.call(cfg[cfg.length - 1], 'layout') : true,"
            "      opts: document.querySelectorAll('#pv-opts .pv-opt').length,"
            "      status: !!document.querySelector('#statusbar [data-a=layout]')"
            "    };"
            "    await DGM.state.setBodyNow(d.id, 'flowchart TD\\n  A --> B\\n');"
            "    cfg.length = 0;"
            "    await DGM.preview.render();"
            "    out.flow = {"
            "      detected: DGM.state.isMindmapDoc(DGM.state.doc(d.id)),"
            "      layout: cfg.length ? String(cfg[cfg.length - 1].layout || '') : '',"
            "      opts: document.querySelectorAll('#pv-opts .pv-opt').length,"
            "      status: !!document.querySelector('#statusbar [data-a=layout]')"
            "    };"
            "    await DGM.state.setBodyNow(d.id, 'architecture-beta\\n  group api(cloud)[API]\\n  service db(database)[DB] in api\\n  service server(server)[SRV] in api\\n  db:R -- L:server\\n');"
            "    cfg.length = 0;"
            "    await DGM.preview.render();"
            "    const st3 = document.querySelector('#canvas-stage');"
            "    const svg3 = st3 && st3.querySelector('svg');"
            "    out.arch = {"
            "      detected: DGM.state.isArchitectureDoc(DGM.state.doc(d.id)),"
            "      svg: !!svg3,"
            "      services: svg3 ? svg3.querySelectorAll('.architecture-service').length : 0,"
            "      err: !!(st3 && st3.querySelector('.preview-error')),"
            "      hasLayout: cfg.length ? Object.prototype.hasOwnProperty.call(cfg[cfg.length - 1], 'layout') : true,"
            "      opts: document.querySelectorAll('#pv-opts .pv-opt').length,"
            "      status: !!document.querySelector('#statusbar [data-a=layout]'),"
            "      subtitle: (document.querySelector('#preview-sub') || {}).textContent || ''"
            "    };"
            "    await DGM.state.closeDoc(d.id);"
            "  } finally { mm0.initialize = rawInit; }"
            "  return JSON.stringify(out);"
            "})()"
        )
        log(f"脑图/架构图渲染: {mm}")
        try:
            r = json.loads(mm or "{}")
            if r.get("noMermaid"):
                fails.append("断言 4c2 拿不到 mermaid（vendor 没加载？）")
            else:
                m = r.get("mm") or {}
                if not m.get("detected"):
                    fails.append("`mindmap` 头部没有被识别成脑图")
                if not m.get("svg") or not m.get("nodes"):
                    fails.append(f"脑图没有渲染出图（mermaid 的 layout 被传进去了？）：{m}")
                if m.get("err"):
                    fails.append(f"脑图渲染落进报错面板：{m}")
                if m.get("hasLayout"):
                    fails.append(f"脑图的 initialize 配置里不该有 layout：{m}")
                if m.get("opts") != 3 or m.get("status"):
                    fails.append(f"脑图不该有布局入口（顶栏 3 颗 = 外观+字号+配色，状态栏隐藏）：{m}")
                f = r.get("flow") or {}
                if f.get("detected"):
                    fails.append("flowchart 被误判成脑图")
                if f.get("layout") != "elk":
                    fails.append(f"flowchart 仍应拿到默认 elk 布局：{f}")
                if f.get("opts") != 4 or not f.get("status"):
                    fails.append(f"flowchart 的布局入口不该消失（顶栏应为 4 颗）：{f}")
                a = r.get("arch") or {}
                if not a.get("detected"):
                    fails.append("`architecture-beta` 头部没有被识别成架构图")
                if not a.get("svg") or not a.get("services"):
                    fails.append(f"架构图没有渲染出图：{a}")
                if a.get("err"):
                    fails.append(f"架构图渲染落进报错面板：{a}")
                if a.get("hasLayout"):
                    fails.append(f"架构图的 initialize 配置里不该有 layout：{a}")
                if a.get("opts") != 3 or a.get("status"):
                    fails.append(f"架构图不该有布局入口（顶栏 3 颗 = 外观+字号+配色，状态栏隐藏）：{a}")
                if "fcose" not in str(a.get("subtitle", "")):
                    fails.append(f"架构图副标题没有说明固定布局：{a}")
        except Exception as e:
            fails.append(f"断言 4c2 解析失败：{e} / {mm}")

        # ---- 最后一步：截屏框选 overlay 的拖拽（会把这一页导航走，必须放最后）----
        fails.extend(capture_overlay_check(cdp, ui_port))

        log("")
        if fails:
            for f in fails:
                log("✗ " + f)
            return 1
        log("✓ 整窗交互在浏览器原型里是活的（菜单可命中、可弹出）")
        return 0
    finally:
        if cdp:
            cdp.close()
        proc.kill()
        srv.shutdown()


if __name__ == "__main__":
    sys.exit(main())
