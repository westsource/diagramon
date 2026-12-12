/* PlantUML：页内渲染（@plantuml/core，官方 TeaVM→JS 构建 + Graphviz WASM 布局）。
 *
 * - 资产在 `/plantuml/plantuml.js`（ESM）+ `/plantuml/viz-global.js`（经典脚本，须先加载），
 *   `crates/assets` 的第七个挂载点，**故意不放在 `ui/vendor/`**：
 *   `build.frontendDist = "../ui"` 会把 ui 再嵌进 exe 一份，4.5MB 会变成 9MB。
 * - 单例懒加载：首次用到才加载，之后复用（spike 实测冷启动 ~0.7–0.9s，热态 ~20ms）。
 *   失败不缓存，下次还能重试（资产可能刚被取资产脚本补齐）。
 * - **错误形态与其它引擎根本不同**（spike 实测，1.2026.10）：多数语法错误不抛异常，
 *   而是"成功"返回一张画着错误信息的 SVG。可靠判据是 SVG 里的 `[From textarea (line N)]`
 *   标记（正常图没有它）；行号 1 起、无列号。这里把它抽成结构化错误抛出，
 *   让 preview.js / validate.js 走与 D2 相同的 describeError 管线。
 *   缺 `@enduml` 会被引擎宽容地正常渲染（与桌面版 PlantUML 一致），不算错误。
 * - 并发调用无需自行串行化：1.2026.10 的 renderToString 内部已排队（spike 5 并发实测通过）。
 */
window.DGM = window.DGM || {};
(function () {
  "use strict";

  const t = (k, v) => DGM.i18n.t(k, v);

  let enginePromise = null;
  /** 引擎是否已经就绪（viz 脚本 + ESM import + 首次探测渲染完成）—— 首开要给用户一个加载态 */
  let ready = false;
  /** 上次渲染的缓存（同一份正文的重渲染很多：敲字、切视图、换主题） */
  let last = { key: null, svg: null };
  /** 首次渲染探测的超时上限（毫秒）—— spike 实测冷启动 <1s，20s 是极宽裕的兜底 */
  const PROBE_TIMEOUT_MS = 20000;

  /** 错误图判据：`[From textarea (line N)]`（spike 实测，空输入/截断的错误图也带它）。 */
  const ERR_LINE_RE = /\[From textarea \(line (\d+)\)/;

  /** 加载 viz-global.js（经典脚本，UMD 把 Viz 挂到全局；必须先于 plantuml.js）。 */
  function loadViz() {
    if (window.Viz) return Promise.resolve();
    return new Promise((resolve, reject) => {
      const s = document.createElement("script");
      s.src = "/plantuml/viz-global.js";
      s.onload = () => resolve();
      s.onerror = () => reject(new Error("viz-global.js load failed"));
      document.head.appendChild(s);
    });
  }

  /** 回调式 renderToString → Promise（恰好一个回调被调一次；引擎内部排队）。 */
  function renderRaw(mod, body, opts) {
    return new Promise((resolve, reject) => {
      let settled = false;
      const done = (fn, v) => {
        if (!settled) {
          settled = true;
          fn(v);
        }
      };
      try {
        mod.renderToString(
          String(body == null ? "" : body).split(/\r\n|\r|\n/),
          (svg) => done(resolve, { ok: true, svg }),
          (err) => done(resolve, { ok: false, err: String(err) }),
          opts,
        );
      } catch (e) {
        done(reject, e);
      }
    });
  }

  /**
   * 错误图 SVG → 结构化错误（与 D2.describeError 的产物同形：{line, col, text}）。
   * 不是错误图返回 null。text 取错误图里的源码回显与诊断文本（给人与模型都能读）。
   */
  function errorFromSvg(svg) {
    const m = ERR_LINE_RE.exec(String(svg || ""));
    if (!m) return null;
    let text = "";
    try {
      const doc = new DOMParser().parseFromString(svg, "image/svg+xml");
      const parts = [...doc.querySelectorAll("text")]
        .map((n) => n.textContent || "")
        .filter((s) => s.trim() && !/^\[From textarea/.test(s) && !/^PlantUML version/.test(s));
      text = parts.join(" ").trim();
    } catch (e) {
      /* 解析不了就用行号兜底 */
    }
    return { line: Number(m[1]), col: 1, text: text || "Syntax Error" };
  }

  /**
   * 探测引擎真能渲染：import 成功不保证 WASM 初始化成功（第一次渲染才炸）。
   * 用时序图（不走 Graphviz）+ 类图（走 Graphviz WASM）各探一次，两条布局路都验到。
   */
  async function probe(mod) {
    let timer = null;
    try {
      await Promise.race([
        (async () => {
          const seq = await renderRaw(mod, "@startuml\nA -> B: ping\n@enduml");
          if (!seq.ok || !/<svg[\s>]/.test(seq.svg)) throw new Error(seq.err || "probe: no SVG");
          const cls = await renderRaw(mod, "@startuml\nclass A\nclass B\nA <|-- B\n@enduml");
          if (!cls.ok || !/<svg[\s>]/.test(cls.svg)) throw new Error(cls.err || "probe: no SVG");
        })(),
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error("PlantUML engine probe timed out")), PROBE_TIMEOUT_MS);
        }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  }

  function load() {
    if (!enginePromise) {
      enginePromise = loadViz()
        .then(() => import("/plantuml/plantuml.js"))
        .then(async (m) => {
          if (typeof m.renderToString !== "function") {
            throw new Error("plantuml.js: renderToString is not a function");
          }
          await probe(m);
          ready = true;
          return m;
        })
        .catch((err) => {
          // 不留失败的 promise：资产补齐后（或离线守卫放行后）还能重试
          enginePromise = null;
          throw new Error(t("preview.plantuml.unavailable", { msg: (err && err.message) || String(err) }));
        });
    }
    return enginePromise;
  }

  function isReady() {
    return ready;
  }

  /** 预热：只在「最近打开过 .puml」时由 main.js 调，失败静默（不能因为预热弹错）。 */
  function warmup() {
    load().catch(() => {});
  }

  /**
   * 正文 → SVG 文本（交给 preview.js 的 mountSvg 挂载）。
   * 错误图不挂上舞台：抽成 {line, col, text} 塞进 Error.message（JSON），
   * 由 describeError 还原 —— 与 D2 的错误管线同形。
   */
  async function renderSvg(body, opts) {
    const key = JSON.stringify(opts || {}) + "\u0000" + body;
    if (last.key === key && last.svg) return last.svg;
    const mod = await load();
    const r = await renderRaw(mod, body, opts);
    if (!r.ok) {
      throw new Error(JSON.stringify([{ line: 0, col: 0, text: r.err }]));
    }
    const structured = errorFromSvg(r.svg);
    if (structured) {
      throw new Error(JSON.stringify([structured]));
    }
    last = { key, svg: r.svg };
    return r.svg;
  }

  /**
   * PlantUML 的错误载荷 → `{line, col, text}`；不是本引擎的形态就返回 null（交给通用解析）。
   * 与 D2.describeError 同一契约：多条只取第一条（行号足够把光标带过去）。
   */
  function describeError(raw) {
    let arr = null;
    try {
      arr = JSON.parse(String(raw == null ? "" : raw));
    } catch (e) {
      return null;
    }
    if (!Array.isArray(arr) || !arr.length) return null;
    const first = arr[0] || {};
    if (typeof first.text !== "string") return null;
    return {
      line: Number(first.line) || 0,
      col: Number(first.col) || 0,
      text: arr.length > 1 ? first.text + " " + t("preview.d2.moreErrors", { n: arr.length - 1 }) : first.text,
    };
  }

  DGM.plantuml = { warmup, renderSvg, describeError, isReady };
})();