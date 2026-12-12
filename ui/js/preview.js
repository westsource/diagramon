/* 预览面：mermaid / graphviz / D2 页内真渲染 + 画布手势 + 位图导出。
 *
 * - 文本型（Mermaid / DOT / D2）：先 parse 校验再 render，报错解析出行号，不留在页面上
 *   半渲染的残迹。DOT 走 vendor 里的 graphviz（ESM，加载失败时显式提示）；
 *   D2 走 `/d2/index.js`（11MB 的官方 wasm 构建，单例懒加载 + 首开加载态，见 `ui/js/d2.js`）。
 * - 渲染失败会额外发一次 `doc:render-error`（载荷 `{docId, format, line, raw}`）：
 *   AI 的「渲染校验回环」靠它把报错原文回喂模型自动修正一次。`raw` 是上游原文。
 * - 画布型（drawio / Excalidraw）：交给 `DGM.canvas`（同源 iframe 承载面），
 *   本模块只切可见面并把工具条/缩放接到承载页的钩子上。
 * - 手势：滚轮平移 / Shift 横向 / Ctrl 以光标为中心缩放 / 拖拽 / 双击适应视图。
 * - 视口：自动适应发生在三处 —— **文档第一次挂上（初始化）**、用户显式「适应视图」、
 *   以及设置项 `editor.fit_on_resize`（默认开）打开时的**渲染区域尺寸变化**（拖分隔条 /
 *   开合面板 / 切视图模式 / 缩放窗口）。其余重渲染（敲字 / 换主题）不动用户的缩放与位置。
 *   空文档占位（正文被清空）也算一次「还没初始化」—— 再粘贴进来的图会重新适应。
 * - 动态尺寸只经 CSS 自定义属性（--pan-x/--pan-y/--zoom）。
 */
window.DGM = window.DGM || {};
(function () {
  "use strict";

  const state = DGM.state;
  const t = (k, v) => DGM.i18n.t(k, v);
  const icon = DGM.icon;
  const { $, h, esc } = DGM.dom;

  const MIN_SCALE = 0.2;
  const MAX_SCALE = 30;

  let stage = null;
  let viewport = null;
  let lastSvg = ""; // 最近一次渲染出的 SVG 文本（导出用）
  let lastFormat = null;
  let renderToken = 0;
  let renderTimer = 0;

  const view = {
    scale: 1,
    x: 0,
    y: 0,
  };

  /* 视口的三条账（2026-10-14 用户反馈：改之前每敲一个字就跳一次缩放与位置）：
   * - targetDoc：上一次渲染的目标文档 —— 换了目标才算一次新的「初始化」；
   * - fittedFor：这一次目标里已经按画布适应过的文档 id（失败不记账，下次重试）；
   *   正文清空（`note` 的空文档占位）会把它作废 —— 那是「舞台上没有图」，不是重渲染。
   * - mountedDoc：舞台里当前挂着哪份文档的 SVG（占位内容会把它清成 null）。
   * 自动适应只发生在「初始化」（目标文档第一次真正挂上图）、显式「适应视图」与
   * （设置开着时的）渲染区域尺寸变化 —— 之后的重渲染（敲字 / 换主题 / 切视图模式）
   * 一律保留用户自己调过的缩放与位置。 */
  let targetDoc = null;
  let fittedFor = null;
  let mountedDoc = null;
  /** 已经为哪些文档提示过「该文档有 N 个板」（只提示一次） */
  const notedBoards = new Set();

  function nodes() {
    stage = stage || $("#canvas-stage");
    viewport = viewport || $("#canvas-viewport");
    return { stage, viewport };
  }

  function clamp(v, lo, hi) {
    return Math.max(lo, Math.min(v, hi));
  }

  function apply() {
    const { stage } = nodes();
    if (!stage) return;
    stage.style.setProperty("--pan-x", view.x + "px");
    stage.style.setProperty("--pan-y", view.y + "px");
    stage.style.setProperty("--zoom", String(view.scale));
    const val = $("#zoom-val");
    if (val) val.textContent = Math.round(view.scale * 100) + "%";
    state.ui.zoom = view.scale;
    // 鹰眼只读视口：文本型每次 pan/zoom 都走这里（画布型由承载页的 __hostOverview 轮询）
    if (DGM.minimap) DGM.minimap.setTextView(view);
    if (DGM.shell && DGM.shell.renderStatus) DGM.shell.renderStatus();
  }

  function setPannable(on) {
    const { stage, viewport } = nodes();
    if (!stage || !viewport) return;
    stage.classList.toggle("pannable", !!on);
    viewport.classList.toggle("is-pannable", !!on);
    viewport.classList.toggle("no-pan", !on);
  }

  function resetView() {
    view.scale = 1;
    view.x = 0;
    view.y = 0;
    apply();
  }

  /**
   * 占位内容（加载中 / 空文档 / 报错 / 大文档护栏）不跟用户的缩放平移跑 ——
   * 但也**不改**用户的视口：只把 DOM 上的变换临时归零，图解回来时 mountSvg 里的
   * apply() 原样还原。（归零是必须的：用户在 400% 且平移出去时，报错文字不能跟着跑出屏外。）
   */
  function parkTransform() {
    const { stage } = nodes();
    if (!stage) return;
    stage.style.setProperty("--pan-x", "0px");
    stage.style.setProperty("--pan-y", "0px");
    stage.style.setProperty("--zoom", "1");
  }

  function contentSize() {
    const { stage } = nodes();
    const el = stage && stage.firstElementChild;
    if (!el) return null;
    if (el.tagName && el.tagName.toLowerCase() === "svg") {
      const s = svgSize(el);
      if (s.w && s.h) return s;
    }
    const w = el.scrollWidth || el.offsetWidth;
    const h = el.scrollHeight || el.offsetHeight;
    return w && h ? { w, h } : null;
  }

  /**
   * 按画布大小适应内容，并把视口居中。
   *
   * 返回**是否真的适应了**（视口还没尺寸、内容还没挂上时是 false）—— 调用方
   * （mountSvg）据此决定要不要把这份文档记成「已初始化」，好在下次重渲染时重试。
   */
  function fit() {
    // 画布型：缩放归承载页管（它暴露 __hostFit，把所有内容整体放进视口并居中）
    if (canvasMode) {
      // 承载页的裁决要如实用起来：它没内容可适配（空文档 / 画布还没起来）时回 false，
      // 那就**不记 markFitted** —— 记账的语义是"这份文档这一次目标里已经适应过了"，
      // 没适应成就不该记账（否则以后再没有重试的机会）。
      if (!DGM.canvas.hostFit(lastFormat)) return false;
      markFitted();
      return true;
    }
    const { viewport } = nodes();
    if (!viewport) return false;
    const size = contentSize();
    if (!size) return false;
    const rect = viewport.getBoundingClientRect();
    if (!rect.width || !rect.height) return false;
    const pad = 36;
    const s = clamp(Math.min((rect.width - pad) / size.w, (rect.height - pad) / size.h), MIN_SCALE, MAX_SCALE);
    view.scale = s;
    view.x = (rect.width - size.w * s) / 2;
    view.y = (rect.height - size.h * s) / 2;
    apply();
    markFitted();
    return true;
  }

  /** 画布型：等承载页真正把图加载出来再适应。
   *
   * `canvas.show()` 只负责发 load，drawio 的 graph 是异步建好的；立刻调 `__hostFit`
   * 会拿到 false（没图可适配），于是画布停在 drawio 的默认左上角。这里按 100ms
   * 重试一小段，成功即 `markFitted()`，失败（空文档）就自然放弃。
   */
  function fitCanvasWhenReady(id) {
    clearTimeout(canvasFitTimer);
    let tries = 0;
    const tick = () => {
      const d = state.activeDoc();
      if (!canvasMode || !d || d.id !== id) return;
      if (fit()) return;
      if (++tries <= 100) canvasFitTimer = setTimeout(tick, 100);
    };
    tick();
  }

  /** 视口「初始化」记账：这一次适应之后，本份文档的重渲染不再自动动缩放与位置。 */
  function markFitted() {
    const d = state.activeDoc();
    if (d) fittedFor = d.id;
  }

  /* ------------------------------------------------- 渲染区域尺寸变化 → 自动适应 */

  /**
   * 设置项 `editor.fit_on_resize`（默认开）：渲染区域尺寸一变（拖分隔条、开合侧栏 /
   * AI 面板 / 底部面板、切视图模式、缩放窗口），就等同用户点了一次「适应视图」。
   * 关掉时视口仍只在「初始化」与显式适应时变（见文件头的视口约定）。
   */
  function autoFitOnResize() {
    const s = state.settings;
    return !!(s && s.editor && s.editor.fit_on_resize !== false);
  }

  /** 拖拽时尺寸每帧变一次；适配合并成每帧最多一次，别把 fit 排成一队。 */
  let autoFitRaf = 0;

  function scheduleAutoFit() {
    if (autoFitRaf) return;
    autoFitRaf = requestAnimationFrame(() => {
      autoFitRaf = 0;
      if (!autoFitOnResize()) return;
      // 占位态（加载中 / 空文档 / 报错 / 大文档护栏）没有可适配的图：
      // 报错文字、提示框都不是"内容"，别把它们当图去适配。
      if (!DGM.preview.hasContent()) return;
      fit();
    });
  }

  /**
   * 盯住渲染区域的尺寸。首帧回调只是基线（`observe()` 会立刻回一次当前尺寸），
   * 那一次不能被当成"用户改了大小"，否则设置一开就可能多一次无谓的适应。
   *
   * 画布型（drawio / Excalidraw）的适配由承载页的 `__hostFit` 落地 —— `fit()` 里
   * 已经分流，这里不用另开一条路。
   */
  function watchViewportResize() {
    const { viewport } = nodes();
    if (!viewport || typeof ResizeObserver === "undefined") return;
    let base = null;
    const ro = new ResizeObserver((entries) => {
      const box = entries[entries.length - 1];
      if (!box) return;
      const w = box.contentRect.width;
      const h = box.contentRect.height;
      if (!base) {
        base = { w, h };
        return;
      }
      if (base.w === w && base.h === h) return;
      base = { w, h };
      scheduleAutoFit();
    });
    ro.observe(viewport);
  }

  function zoomBy(factor, origin) {
    if (canvasMode) {
      DGM.canvas.hostZoomBy(lastFormat, factor);
      return;
    }
    const { viewport } = nodes();
    if (!viewport) return;
    const rect = viewport.getBoundingClientRect();
    const cx = origin ? origin.x - rect.left : rect.width / 2;
    const cy = origin ? origin.y - rect.top : rect.height / 2;
    const next = clamp(view.scale * factor, MIN_SCALE, MAX_SCALE);
    const k = next / view.scale;
    view.x = cx - (cx - view.x) * k;
    view.y = cy - (cy - view.y) * k;
    view.scale = next;
    apply();
  }

  /* ------------------------------------------------------------------ 提示态 */

  /** 当前可见面是不是画布承载（决定缩放/导出往哪条路走）。 */
  let canvasMode = false;
  // 画布型首次挂上/切换标签后的适应重试（承载页 load 是异步的，第一次 __hostFit 往往还没图）
  let canvasFitTimer = 0;

  /** 从画布承载面切回页内舞台（SVG）。 */
  function exitCanvas() {
    const { stage, viewport } = nodes();
    const wasCanvas = canvasMode;
    canvasMode = false;
    if (stage) stage.hidden = false;
    if (viewport) viewport.classList.remove("is-canvas-host");
    const ct = $("#canvas-tools");
    if (ct) ct.classList.remove("is-canvas");
    if (DGM.canvas) DGM.canvas.hide();
    // 只有**真的从画布面切回来**才清鹰眼。文本图每次重渲染也会走 exitCanvas，
    // 无条件 clear() 会让鹰眼在每敲一次字时先隐藏、挂完新图再显示 —— 用户看到的就是闪动。
    if (wasCanvas && DGM.minimap) DGM.minimap.clear();
  }

  function clearStage() {
    const { stage, viewport } = nodes();
    exitCanvas();
    if (!stage) return;
    stage.innerHTML = "";
    stage.hidden = false;
    setPannable(false);
    resetView();
    // 没有文档了：下一份文档重新「初始化」（重开同一份文件也该重新适应一次）
    targetDoc = null;
    fittedFor = null;
    mountedDoc = null;
    if (viewport) viewport.classList.remove("grabbing");
  }

  function showNode(node) {
    const { stage } = nodes();
    if (!stage) return;
    stage.innerHTML = "";
    stage.appendChild(node);
    mountedDoc = null;
    if (DGM.minimap) DGM.minimap.clear(); // 占位内容（加载/空/报错/护栏）没有可导航的图
    setPannable(false);
    parkTransform(); // 占位内容落在视口正中；用户视口在 view 里原样留着
  }

  function note(text) {
    lastSvg = "";
    // 占位态说明舞台上已经没有图可保了：这一次「已初始化」的记账必须作废，否则
    // 清空正文后再粘贴新代码，会沿用旧图那天调过的缩放与位置（600% 且平移出去 =
    // 新图看不见），而 `fittedFor` 又没有别的复位点（换文档 / 关文档才会清）。
    //
    // **只在这里作废，不在 `errorBox` 里作废**：语法错误在敲字过程中是瞬态的
    // （每敲坏一次就换一次报错框），把它也算成「重新初始化」，会让用户自己调好的
    // 缩放每修好一次就跳一次 —— 那违反文件头的视口约定（重渲染不动用户视口）。
    fittedFor = null;
    showNode(h("div", "preview-note", esc(text)));
  }

  function errorBox(text, jump) {
    lastSvg = "";
    const node = h("div", "preview-error", esc(text));
    // 有行列定位时给一个「跳到出错处」：切到源码视图并把光标钉到出错行列。
    // 按钮只在编辑器侧真的能跳时出现（vendor 缺失的 textarea 回退也能跳）。
    if (jump && jump.line && DGM.editor && (DGM.editor.jumpTo || DGM.editor.gotoLine)) {
      const btn = h("button", "mini-btn pv-jump", esc(t("src.jumpToError")));
      btn.addEventListener("click", () => {
        if (DGM.shell && DGM.shell.setMode) DGM.shell.setMode("source");
        if (DGM.editor.jumpTo) DGM.editor.jumpTo(jump.line, jump.col || 1);
        else DGM.editor.gotoLine(jump.line);
      });
      node.appendChild(btn);
    }
    showNode(node);
  }

  function showLoading() {
    showNode(h("div", "preview-loading", `${icon("refresh", "ico-sm")}<span>${esc(t("preview.rendering"))}</span>`));
  }

  /* ------------------------------------------------------------------ 报错解析 */

  function describeError(raw) {
    const text = String(raw == null ? "" : raw);
    const m = /(?:on\s+)?line[ :]+(\d+)/i.exec(text);
    const line = m ? Number(m[1]) : 0;
    const first = text.split("\n").map((s) => s.trim()).find((s) => s.length) || text;
    return line ? { line, text: t("preview.noRender", { msg: t("common.line") + " " + line + "：" + first }) } : { line: 0, text: first };
  }

  /** mermaid 的解析错误：优先读 err.hash 里的结构化行列，读不到再退化到
   *  describeError 的正则文本扫描（走 err.message，比如 "Parse error on line N"）。
   *
   *  mermaid 12 实测的 hash 形态有三种（解析器来源不同）：
   *  ① hash.loc = { start:{line,column}, end:{...} }        —— 新版 parser；
   *  ② hash.loc = { first_line, first_column, ... }         —— jison 原生（1 基）；
   *  ③ hash.line（**0 基**）+ hash.first_column             —— git 图等手写 throw。
   *  所以下面 ①② 直接用、③ 要 +1。都取不到时行号记 0（调用方按无定位处理）。
   */
  function describeMermaid(err) {
    const h = err && err.hash;
    let line = 0;
    let col = 0;
    if (h && h.loc) {
      if (h.loc.start && Number.isFinite(h.loc.start.line)) {
        line = h.loc.start.line;
        col = h.loc.start.column;
      } else if (Number.isFinite(h.loc.first_line)) {
        line = h.loc.first_line;
        col = h.loc.first_column;
      }
    } else if (h && Number.isFinite(h.line)) {
      line = h.line + 1;
      col = Number.isFinite(h.first_column) ? h.first_column + 1 : 0;
    }
    const msg = String((err && err.message) || err || "");
    if (!line) {
      const d = describeError(msg);
      return { line: d.line, col: 0, text: d.text };
    }
    const first = msg.split("\n").map((s) => s.trim()).find((s) => s.length) || msg;
    const where = t("common.line") + " " + line + (col ? " " + t("common.col") + " " + col : "");
    return { line, col: col || 1, text: t("preview.noRender", { msg: where + "：" + first }) };
  }

  /* ------------------------------------------------------------------ 尺寸 / 归一化 */

  function svgSize(svg) {
    const vb = svg.getAttribute("viewBox");
    if (vb) {
      const p = vb.trim().split(/[\s,]+/).map(Number);
      if (p.length === 4 && p[2] > 0 && p[3] > 0) return { w: p[2], h: p[3] };
    }
    const px = (v) => {
      const n = parseFloat(v);
      return Number.isFinite(n) && n > 0 ? n : 0;
    };
    return { w: px(svg.getAttribute("width")) || 300, h: px(svg.getAttribute("height")) || 150 };
  }

  /** 把渲染出来的 <svg> 钉到固有像素尺寸：不同引擎的 width="100%" 会撑坏平移缩放。 */
  function normalizeSvg(svg) {
    const { w, h } = svgSize(svg);
    svg.setAttribute("width", String(w));
    svg.setAttribute("height", String(h));
    svg.style.width = w + "px";
    svg.style.height = h + "px";
    svg.style.maxWidth = "none";
    svg.style.display = "block";
  }

  /* ------------------------------------------------------------------ 顶栏渲染选项控件 */

  /** 预览顶栏的「外观 / 布局」控件。
   *
   *  - Mermaid：两颗（外观 = fmt.looks；布局 = fmt.layouts，elk 走懒加载离线包）；
   *  - DOT / D2：一颗布局（引擎清单来自注册表，与状态栏旧入口同一数据源）；
   *  - 画布型与其它没有选项的格式：整组隐藏。
   *  点选落 `d.look` / `d.layout`（文档级），点完立即重渲染；Rust 侧同时按**文件路径**
   *  记进 `render-opts.json`，下次打开这个文件就恢复这次的选择（未保存标签页没有路径，
   *  记不了 —— 首次保存那一刻才落上）。
   */
  let optsKey = null;

  function renderOpts(d) {
    const host = document.getElementById("pv-opts");
    if (!host) return;
    // 泳道图、脑图与架构图都没有可选的引擎布局（依次固定 `swimlane`、`cose-bilkent`、
    // 架构图自己的 fcose）；把它们放进 key，用户把头部改成 `swimlane-beta` / `mindmap` /
    // `architecture-beta` 时按钮要立刻消失（key 不包含正文，必须显式带上）。
    const swimlane = !!d && state.isSwimlaneDoc(d);
    const mindmap = !!d && state.isMindmapDoc(d);
    const architecture = !!d && state.isArchitectureDoc(d);
    const head = swimlane ? "sw" : mindmap ? "mm" : architecture ? "arch" : "";
    // 配色也进 key：换了色系按钮上的名字/圆点必须立刻跟上（否则显示还是旧的那档）
    const key = d
      ? [d.id, d.format, d.look || "", d.layout || "", d.font_size == null ? "" : d.font_size, d.scheme === undefined || d.scheme === null ? "auto" : d.scheme, head].join("|")
      : "";
    if (key === optsKey) return;
    optsKey = key;
    host.innerHTML = "";
    if (!d) return;
    const fmt = state.docFmt(d);
    const looks = fmt.looks || [];
    const layouts = swimlane || mindmap || architecture ? [] : fmt.layouts || [];
    // 画布型（drawio / Excalidraw）没有外观/布局，但**有配色**：原色与色系存在文件里。
    // PlantUML 第一版不做配色（Rust palette 恒 no-op）：不放配色按钮，免得点了"已应用 0 处"
    // 或白烧一次 AI 配色调用。
    const canPalette = ((state.isTextDoc(d) && d.format !== "plantuml") || d.format === "drawio" || d.format === "excalidraw")
      && (state.palettes || []).length > 0;
    // 统一字号只对文本渲染格式有意义；画布型逐元素设字号，顶栏不放这颗按钮。
    const canFont = state.isTextDoc(d);
    if (!looks.length && !layouts.length && !canPalette && !canFont) return;
    if (looks.length) host.appendChild(buildOptBtn(d, "look", t("preview.look"), looks, optsCurLook(d)));
    if (layouts.length) host.appendChild(buildOptBtn(d, "layout", t("preview.layoutName"), layouts, d.layout || layouts[0]));
    if (canFont) host.appendChild(buildFontBtn(d));
    if (canPalette) host.appendChild(buildPaletteBtn(d));
  }

  /* ------------------------------------------------------------------ 自动配色 */

  /** 色系的中文/英文名（名字的真源在 `app_info.palettes`，这里只按语言取）。 */
  function paletteName(id) {
    const p = state.palette(id);
    if (!p) return t("preview.paletteNone");
    return DGM.i18n.lang === "en-US" ? p.name_en : p.name_zh;
  }

  /** 色系在按钮/菜单里的那个圆点：取 `main` 角色的描边色（当前主题下的那一套）。 */
  function paletteDot(id) {
    const p = state.palette(id);
    const dark = document.documentElement.dataset.theme === "dark";
    const role = p && (p.roles || []).find((r) => r.role === "main");
    if (!role) return "var(--faint)";
    const sw = dark ? role.dark : role.light;
    return (sw && sw.stroke) || "var(--faint)";
  }

  /** 选一个色系：**写进正文**（配色是内容，不是视图）。
   *
   *  于是 `源码窗口 → 渲染` 是同一份真源；是否落盘交给「设置 → 编辑器 → 自动保存」。
   *  不写正文的话，用户换了工具/离开本应用就看不到颜色，而"文件里有什么"才是可交付的东西。
   */
  async function applyScheme(d, scheme, mode) {
    await state.setScheme(d.id, scheme);
    // setScheme 内部会 `upsertDoc`：`d` 可能是**旧对象**了，重新取一次再读 scheme，
    // 否则读到的还是改之前的值（真机上表现成"选了色系却提示已关闭"）。
    const live = state.doc(d.id) || d;
    if (!state.schemeOf(live)) {
      schedule(); // 置空 = 不上色（清块由「无」那条路径负责）
      return;
    }
    if (state.isCanvasDoc(live)) {
      await paintCanvas(live, mode || "only_uncolored");
      return;
    }
    await paintDoc(live, mode || "only_uncolored");
  }

  /** 把正文写回某个文档：活动文档走编辑器（撤销栈 + 源码窗格），其余走状态层。 */
  async function writeBodyFor(docId, text, hold) {
    const act = state.activeDoc();
    if (act && act.id === docId && DGM.editor && DGM.editor.applyBody) {
      await DGM.editor.applyBody(text, { hold: !!hold });
    } else {
      await state.setBodyNow(docId, text, { hold: !!hold });
    }
  }

  /** 这份正文里有没有我们自己写的配色块（三种格式的注释前缀不同）。 */
  function hasPaletteBlock(d) {
    const body = String((d && d.body) || "");
    return body.includes("dgm-palette:begin");
  }

  /** 老文件迁移：应用里记过色系、但正文里还没有块 ⇒ 补写进缓冲区。
   *
   *  `hold: true`：只改缓冲区、**不参与自动保存** —— 打开文件不该悄悄写盘。
   *  每个文档只试一次（失败/无可上色不反复打扰）。
   */
  const migrated = new Set();
  async function migratePalette(d) {
    if (!d || !state.isTextDoc(d) || migrated.has(d.id)) return false;
    migrated.add(d.id);
    const eff = state.schemeOf(d);
    if (!eff || hasPaletteBlock(d)) return false;
    try {
      const res = await state.paint(d.body, d.format, eff, "only_uncolored");
      if (!res.changed) return false;
      await writeBodyFor(d.id, res.body, true);
      DGM.status(t("preview.palette.migrated", { name: paletteName(eff) }), "");
      return true;
    } catch (e) {
      return false; // 序列图之类不支持：静默，预览照常
    }
  }

  /** 按"当前生效的色系"重排正文（不动选择）。连线开关变化后也走这条。 */
  async function paintDoc(live, mode, opts) {
    const eff = state.schemeOf(live);
    if (!eff) return;
    const res = await state.paint(live.body, live.format, eff, mode);
    const picked = { applied: res.applied, skipped: res.skipped, removed: res.styles_removed };
    // 走编辑器写回：源码窗口要跟着变（否则预览换了色、左边还是旧文本），
    // 而且这条路径会把改动算进撤销栈。
    // 缓冲区的改动：**不再 hold** —— 落不落盘由「设置 → 编辑器 → 自动保存」决定
    // （hold 会把这轮改动从自动保存里摘掉，那正是旧"视图色"的语义）。
    if (res.changed) await writeBodyFor(live.id, res.body, !!(opts && opts.hold));
    const bits = [t("preview.palette.applied", { name: paletteName(eff), n: picked.applied })];
    if (picked.skipped) bits.push(t("preview.palette.skipped", { n: picked.skipped }));
    if (picked.removed) bits.push(t("preview.palette.removed", { n: picked.removed }));
    DGM.status(bits.join(" · "), picked.skipped ? "warn" : "ok");
    schedule();
  }

  /** 画布正文以谁为准：正常情况用 flush 回来的（画布有最新编辑）；正文被外部
   *  改过而画布还没看到时用正文（例如刚 setBody / 导入后立刻点配色）。 */
  function canvasSource(live, flushed) {
    const body = live.body || "";
    if (typeof flushed !== "string" || !flushed.trim()) return body;
    const seen = DGM.canvas.lastApplied ? DGM.canvas.lastApplied(live.format) : null;
    if (seen != null && seen !== body) return body;
    return flushed;
  }

  /** 画布型配色：先 flush 画布拿到最新正文，改完再让承载页重载。
   *
   * 不能走 `paintDoc`：画布的正文不是编辑器里的文本，写状态层后必须让承载页看到，
   * 而 `canvas.show` 对同一文档刻意不重载（保护撤销历史）—— 用 `canvas.reload` 绕过。
   */
  async function paintCanvas(live) {
    if (!DGM.canvas || !DGM.canvas.supports(live.format)) {
      throw new Error(t("preview.canvas.noHost", { name: state.docFmt(live).name, id: live.format }));
    }
    const eff = state.schemeOf(live);
    if (!eff) return;
    // Excalidraw 的正文就是场景 JSON，`scene` 事件会即时写回 `live.body`；
    // 它的 `flush('excalidraw')` 要等一次 getScene 往返（实测常要 4s 超时才落）。
    // 配色/清除没必要付这个延迟，直接用正文；drawio 的正文靠 autosave 去抖，仍需 flush。
    // 配色只认当前画布：打开大张 drawio 后画布可能还在载入（或还没切到这份文档），
    // 此时 flush 拿到的是上一份/半截图。先让 show 对一遍文档，再 flush（它会等载入完成）。
    if (live.format === "drawio" && DGM.canvas.show) {
      try {
        DGM.canvas.show(live);
      } catch (e) {
      }
    }
    const flushed = live.format === "drawio" ? await DGM.canvas.flush(live.format).catch(() => null) : null;
    const src = canvasSource(live, flushed);
    // 画布型始终整篇重排：原色已经存进文件（dgmOriginal），「无」能逐元素恢复，
    // 所以覆盖手写颜色是可逆的；否则打开一张"已经都有颜色"的画布，配色会全部跳过。
    const res = await state.paint(src, live.format, eff, "all");
    const picked = { applied: res.applied, skipped: res.skipped, removed: res.styles_removed };
    if (res.changed) {
      await state.setBodyNow(live.id, res.body);
      DGM.canvas.reload(state.doc(live.id) || live);
    }
    const bits = [t("preview.palette.applied", { name: paletteName(eff), n: picked.applied })];
    if (picked.skipped) bits.push(t("preview.palette.skipped", { n: picked.skipped }));
    if (picked.removed) bits.push(t("preview.palette.removed", { n: picked.removed }));
    DGM.status(bits.join(" · "), picked.skipped ? "warn" : "ok");
    schedule();
  }

  /** 按文档类型选择写回路径（文本走编辑器，画布走承载页重载）。 */
  async function paintForDoc(live, mode) {
    if (state.isCanvasDoc(live)) return paintCanvas(live);
    return paintDoc(live, mode);
  }

  function buildPaletteBtn(d) {
    const cur = state.schemeOf(d);
    const b = h("button", "mini-btn pv-opt");
    b.title = t("preview.paletteTip");
    b.innerHTML =
      `<i class="pv-dot" style="background:${esc(paletteDot(cur))}"></i>` +
      `<span>${esc(t("preview.palette"))} · <span class="pv-opt-val">${esc(paletteName(cur))}</span></span>` +
      icon("chevD", "ico-sm");
    b.addEventListener("click", (e) => {
      e.stopPropagation(); // showPop 的约定：锚点点击不能进文档级「点外关闭」监听
      openPaletteMenu(d, b);
    });
    return b;
  }

  function openPaletteMenu(d, anchor) {
    const cur = state.schemeOf(d);
    const items = (state.palettes || []).map((p) => ({
      label: paletteName(p.id), check: true, on: p.id === cur, dot: paletteDot(p.id), v: p.id,
    }));
    items.unshift({ label2: t("preview.paletteMenu") });
    // 「无」与色系并列：选中它就是**清掉已上色的那段**并把这份文档的色系置为关闭。
    // 不再单独挂一个「关闭」——两个入口做同一件事只会让人猜它们有什么区别。
    items.push({
      label: t("preview.paletteNone"),
      check: true,
      on: cur === "",
      dot: "var(--faint)",
      act: "clear",
    });
    // 分隔：色系选择（含「无」）与下面的"动作"（重排 / 让 AI 挑）不是一类东西
    items.push({ sep: true });
    items.push({ label: t("preview.paletteWrite"), icon: "save", act: "write" });
    items.push({ label: t("preview.paletteAi"), icon: "sparkles", act: "ai" });
    items.push({ sep: true });
    // 连线开关：全局偏好（设置 → 外观里也有），这里只是就近入口
    items.push({
      label: t("preview.paletteEdges"),
      icon: "swap",
      check: true,
      on: !(state.settings && state.settings.palette_edges === false),
      act: "edges",
    });
    items.push({ sep: true }, { label2: t("preview.paletteFooter") });

    const r = anchor.getBoundingClientRect();
    DGM.pop.show(items, { x: r.left, y: r.bottom + 4 }, async (it) => {
      DGM.pop.hide();
      try {
        if (it.v) await applyScheme(d, it.v, "only_uncolored");
        else if (it.act === "write") {
          // 把当前色系**固化进正文**：跨工具/离线分享才需要（平时颜色只是视图）
          const live = state.doc(d.id) || d;
          if (!state.schemeOf(live)) {
            DGM.status(t("preview.palette.clearNothing"), "");
            return;
          }
          const ok = await DGM.dialogs.confirm({
            title: t("preview.palette.writeTitle"),
            icon: "warn",
            danger: true,
            body: esc(t("preview.palette.writeBody")),
            warn: t("preview.palette.writeWarn"),
            ok: t("preview.palette.writeOk"),
          });
          // 只重排"我们的"节点：手写颜色不该被一次换主题的点击覆盖
          if (ok) await paintForDoc(live, "only_uncolored");
        } else if (it.act === "ai") {
          await pickPaletteWithAi(d);
        } else if (it.act === "clear") {
          await clearScheme(d);
        } else if (it.act === "edges") {
          await toggleEdges();
        }
      } catch (err) {
        DGM.status(t("preview.palette.failed", { msg: (err && err.message) || String(err) }), "err");
      }
    });
  }

  /** 「恢复默认配色」：把程序生成的那一段整块删掉，并把这份文档的色系置为关闭。
   *
   *  为什么置关闭：只删块不改选择的话，下次 AI 应用又会把它染回去 —— 用户会觉得
   *  "清除了但没清掉"。手写样式不碰（只删我们自己标记块里的行）。
   */
  async function clearScheme(d) {
    const live = state.doc(d.id) || d;
    const ok = await DGM.dialogs.confirm({
      title: t("preview.palette.clearTitle"),
      icon: "warn",
      danger: true,
      body: esc(t("preview.palette.clearBody")),
      ok: t("preview.palette.clearOk"),
    });
    if (!ok) return;
    // 画布型：正文由承载页持有，先 flush，清完再让画布重载。
    if (state.isCanvasDoc(live)) {
      const flushed = live.format === "drawio" ? await DGM.canvas.flush(live.format).catch(() => null) : null;
      const src = canvasSource(live, flushed);
      const res = await state.clearPalette(src, live.format);
      if (res.changed) {
        await state.setBodyNow(live.id, res.body);
        DGM.canvas.reload(state.doc(live.id) || live);
      }
      await state.setScheme(live.id, "");
      schedule();
      DGM.status(
        res.changed ? t("preview.palette.cleared") : t("preview.palette.clearNothing"),
        res.changed ? "ok" : "",
      );
      return;
    }
    // ① 本地：删掉我们生成的那一段（确定性、零成本）
    const res = await state.clearPalette(live.body, live.format);
    // 正文改动：落盘由自动保存设置决定（同 applyScheme）
    if (res.changed) await writeBodyFor(live.id, res.body, false);
    await state.setScheme(live.id, "");
    schedule();

    // ② 我们那块之外还有手写/外来颜色吗？有就交给模型（正则清不干净自由格式）
    const now = (state.doc(live.id) || live).body;
    let scan = null;
    try {
      scan = await state.scanPalette(now, live.format);
    } catch (e) {
      scan = null;
    }
    if (!scan || !scan.traces) {
      DGM.status(res.changed ? t("preview.palette.cleared") : t("preview.palette.clearNothing"), res.changed ? "ok" : "");
      return;
    }
    if (!state.hasModels || !state.hasModels()) {
      // 没配模型就如实说"还剩几处"，不要假装清干净了
      DGM.status(t("preview.palette.clearLeft", { n: scan.traces }), "warn");
      return;
    }
    DGM.status(t("preview.palette.cleaning", { n: scan.traces }), "");
    try {
      const code = await DGM.ai.stripColors(live.id);
      const after = await state.scanPalette(code, live.format);
      // 结构校验：模型只许删颜色。节点集合变了就拒绝应用 —— 宁可不干净，也不改坏图。
      if (scan.sig && after && after.sig !== scan.sig) {
        DGM.status(t("preview.palette.clearRefused"), "err");
        return;
      }
      await DGM.editor.applyBody(code, { hold: true });
      DGM.status(t("preview.palette.clearAiDone", { n: after ? after.traces : 0 }), "ok");
    } catch (e) {
      DGM.status(t("preview.palette.clearAiFailed", { msg: (e && e.message) || String(e) }), "err");
    }
  }

  /** 「连线跟随配色」：全局偏好，改完**立刻重渲染** —— 否则老图还带着彩线。
   *
   *  注意这里只 `schedule()`，**不能走 paintDoc**：那是"写入正文"的路径。
   *  配色是渲染期展开的，重画一次就够；写进正文会把"只改预览"变成"改缓冲区"。
   */
  /** 连线开关：连线颜色现在也算**正文内容**（写在配色块里），所以切完要重排正文。 */
  async function toggleEdges() {
    const on = !(state.settings && state.settings.palette_edges === false);
    await state.patchSettings({ palette_edges: !on });
    DGM.status(t(on ? "preview.palette.edgesOff" : "preview.palette.edgesOn"), "");
    const d = state.activeDoc();
    if (d && state.isCanvasDoc(d) && state.schemeOf(d)) await paintCanvas(d, "only_uncolored");
    else if (d && state.isTextDoc(d) && state.schemeOf(d) && hasPaletteBlock(d)) await paintDoc(d, "only_uncolored");
    else schedule();
  }

  /** 「让 AI 挑」：一次短调用，只许它回一个 `{palette, why}` —— 色值仍然不归它。 */
  async function pickPaletteWithAi(d) {
    const list = (state.palettes || [])
      .map((p) => `${p.id}（${DGM.i18n.lang === "en-US" ? p.name_en : p.name_zh}）`)
      .join("、");
    const out = await DGM.ai.askOnce({
      prompt:
        `只根据这张图的结构与命名，从下面这些色系里挑一个最合适的，并给一句不超过 40 字的理由。\n` +
        `只输出一个 JSON 对象：{"palette":"<id>","why":"<理由>"}\n可选：${list}`,
      format: d.format,
      context: d.body,
      docId: d.id,
    });
    const text = (out && out.text) || "";
    const m = /\{[\s\S]*\}/.exec(text);
    if (!m) throw new Error(t("preview.palette.aiNoJson"));
    let picked = null;
    try {
      picked = JSON.parse(m[0]);
    } catch (e) {
      throw new Error(t("preview.palette.aiNoJson"));
    }
    const id = String((picked && picked.palette) || "").trim();
    if (!state.palette(id)) throw new Error(t("preview.palette.aiUnknown", { id }));
    await applyScheme(d, id, "only_uncolored");
    DGM.toast({
      icon: "palette",
      title: t("preview.palette.aiPicked", { name: paletteName(id) }),
      sub: String((picked && picked.why) || "").slice(0, 120),
    });
  }

  /** 当前生效的外观（文档级 > 设置默认 > auto）——按钮上显示的就是它。
   *  转换中心也用这个口径决定要不要把 look 传给引擎（导出供 dialogs.js 复用）。 */
  function optsCurLook(d) {
    if (d.look) return d.look;
    const s = state.settings && state.settings.mermaid && state.settings.mermaid.look;
    return s || "auto";
  }

  function buildOptBtn(d, kind, name, values, cur) {
    const b = h("button", "mini-btn pv-opt");
    b.title = t("preview.renderOptsTip");
    b.innerHTML =
      icon(kind === "look" ? "palette" : "diagram", "ico-sm") +
      `<span>${esc(name)} · <span class="pv-opt-val">${esc(cur)}</span></span>` +
      icon("chevD", "ico-sm");
    b.addEventListener("click", (e) => {
      e.stopPropagation(); // showPop 的约定：锚点点击不能进文档级「点外关闭」监听，否则刚开就被关
      const cur2 = kind === "look" ? optsCurLook(d) : d.layout || values[0];
      const items = values.map((v) => {
        const it = { label: kind === "look" ? t("preview.look." + v) : v, check: true, on: v === cur2, v };
        if (kind === "layout" && v === "elk" && d.format === "mermaid") {
          if (!elkLoaded()) {
            it.disabled = true;
            it.kbd = t("preview.elk.loading");
            loadElk().then(schedule).catch(() => {}); // 后台预热，加载完下次打开就可点
          }
        }
        return it;
      });
      items.unshift({ label2: kind === "look" ? t("preview.lookMenu") : t("preview.layoutMenu") });
      if (kind === "look") items.push({ sep: true }, { label2: t("preview.lookFooter") });
      const r = b.getBoundingClientRect();
      DGM.pop.show(items, { x: r.left, y: r.bottom + 4 }, (it) => {
        DGM.pop.hide();
        if (it.disabled || it.v === cur2) return;
        if (kind === "look") state.setLook(d.id, it.v);
        else state.setLayout(d.id, it.v);
        schedule();
      });
    });
    return b;
  }

  /** 顶栏字号下拉里给用户的常用档位；完整 0–48 仍在 设置 → 编辑器 → 图表字号。 */
  const FONT_SIZES = [12, 14, 16, 18, 20, 24, 28, 32];

  /** 按钮上显示的「当前生效字号」：文档级 > 全局设置 > 引擎默认。 */
  function optsCurFont(d) {
    const own = d && typeof d.font_size === "number" ? d.font_size : null;
    if (own !== null) return own > 0 ? String(own) : t("preview.font.native");
    const g = globalFontSize();
    return g > 0 ? String(g) : t("preview.font.auto");
  }

  /** 文档级字号下拉：只改这份文档，按文件路径记住（与外观/布局同一套）。
   *  选项是「跟随设置」+ 常用档位；不改正文，源码里写死的字号永远优先。 */
  function buildFontBtn(d) {
    const b = h("button", "mini-btn pv-opt pv-font");
    b.title = t("preview.fontTip");
    b.innerHTML =
      `<span>${esc(t("preview.font"))} · <span class="pv-opt-val">${esc(optsCurFont(d))}</span></span>` +
      icon("chevD", "ico-sm");
    b.addEventListener("click", (e) => {
      e.stopPropagation();
      const own = d && typeof d.font_size === "number" ? d.font_size : null;
      const g = globalFontSize();
      const follow = g > 0 ? `${t("preview.fontDefault")} · ${g}` : t("preview.fontDefault");
      const items = [{ label: follow, check: true, on: own === null, v: null }, { sep: true }];
      for (const v of FONT_SIZES) items.push({ label: String(v), check: true, on: own === v, v });
      items.unshift({ label2: t("preview.fontMenu") });
      items.push({ sep: true }, { label2: t("preview.fontFooter") });
      const r = b.getBoundingClientRect();
      DGM.pop.show(items, { x: r.left, y: r.bottom + 4 }, (it) => {
        DGM.pop.hide();
        if ((it.v === null && own === null) || it.v === own) return;
        state.setFontSize(d.id, it.v);
        schedule();
      });
    });
    return b;
  }

  /* ------------------------------------------------------------------ 渲染入口 */

  /**
   * 渲染入口（2026-11-04 用户报「改完源码有时不渲染，切一下视图模式才出来」）。
   *
   * 两个必须同时具备的性质：
   * 1. **同一时刻只允许一个渲染在跑**。mermaid / graphviz / D2 都不是并发安全的：
   *    `mermaid.render()` 用全局配置与共享的 DOM 暂存节点，两次调用叠在一起会互相踩；
   *    而 debounce 只有 60ms，一次 ELK 布局常常上百毫秒 —— 连续敲字本来就会叠出并发
   *    渲染，叠了之后那一次可能**什么都不出**。串行化必须放在这个**唯一入口**上，
   *    只挡 `schedule` 不够：`DGM.preview.render()` 那些显式调用同样会进来。
   * 2. **跑的过程中又被叫了，就跑完再补一次**。`renderToken` 只保证"不挂过期的图"，
   *    不负责重来 —— 被顶掉的那次改动否则永远不会再渲染，表现正是"停在空白，
   *    切一次视图模式（那会再排一次）才出来"。补的那次读的是最新正文，不会挂旧图。
   */
  let rendering = false; // 引擎正在跑
  let renderPending = false; // 跑完之后还要再来一次
  let renderBusy = null; // 正在跑的那一轮（忙时被叫的人 await 它，语义仍是"等我画完"）

  function renderActive() {
    if (rendering) {
      renderPending = true;
      return renderBusy; // 补跑的那一次也在这一轮里，await 它即"画到最新"
    }
    rendering = true;
    renderBusy = (async () => {
      try {
        do {
          renderPending = false;
          await renderOnce();
        } while (renderPending);
      } catch (e) {
        // `renderOnce` 内部已经把引擎错误画成 errorBox 了；这里的兜底只防「它自己抛」
        // 把整条渲染链弄死 —— 那之后所有编辑都不再渲染，正是"必须切模式"那种卡死。
        console.error("[DGM] 渲染失败：", e);
      } finally {
        rendering = false;
        renderBusy = null;
      }
    })();
    return renderBusy;
  }

  function schedule() {
    clearTimeout(renderTimer);
    renderTimer = setTimeout(renderActive, 60);
  }

  /** 预览阈值（app_info.limits），取不到就退成一个很大的数（等于不设防 —— 但不会崩） */
  function L() {
    const l = state.appInfo && state.appInfo.limits;
    return {
      preview_max_lines: (l && l.preview_max_lines) || Number.MAX_SAFE_INTEGER,
      preview_max_bytes: (l && l.preview_max_bytes) || Number.MAX_SAFE_INTEGER,
    };
  }

  function overLimit(body) {
    const lim = L();
    if (lim.preview_max_lines === Number.MAX_SAFE_INTEGER) return false;
    const lines = body.split("\n").length;
    return lines > lim.preview_max_lines || body.length > lim.preview_max_bytes;
  }

  /** 用户点过"仍要渲染"之后，本次会话对这个文档放行 */
  let forceRender = false;

  async function renderOnce() {
    nodes();
    const d = state.activeDoc();
    if (!d) {
      lastFormat = null;
      clearStage();
      const { stage } = nodes();
      if (stage) stage.innerHTML = "";
      setSub("");
      toolsVisible(false);
      return;
    }
    const fmt = state.docFmt(d);
    lastFormat = d.format;
    renderOpts(d); // 顶栏「外观 / 布局」控件随文档/格式显隐与取值

    // 换了目标文档 = 一次新的「初始化」：视口记账作废，这一次挂上图时要重新按画布适应。
    // 同一份文档的重渲染（敲字 / 换主题 / 切视图模式）不走这里 —— 视口保持用户调过的样子。
    if (targetDoc !== d.id) {
      targetDoc = d.id;
      fittedFor = null;
    }

    if (state.isCanvasDoc(d)) {
      renderCanvas(d, fmt);
      return;
    }

    exitCanvas();
    setSub(t("preview.remoteOff"));
    const body = d.body || "";
    if (!body.trim()) {
      toolsVisible(false);
      note(t("preview.empty"));
      return;
    }

    // 大文档护栏：先问一句，而不是默默把 WASM 引擎拖死（决定权在用户，代价要说清）。
    // 阈值来自 app_info.limits（唯一真源在 app-core::guard），前端只比数字、不藏第二份。
    if (!forceRender && overLimit(body)) {
      const lines = body.split("\n").length;
      const kb = Math.round(body.length / 1024);
      const why = lines > L().preview_max_lines
        ? t("preview.guard.tooManyLines", { n: lines, max: L().preview_max_lines })
        : t("preview.guard.tooBig", { n: kb, max: Math.round(L().preview_max_bytes / 1024) });
      const node = h("div", "preview-note pv-guard");
      node.innerHTML =
        `<span>${esc(t("preview.guard.title"))}<br><small>${esc(why)}</small></span>` +
        `<button class="mini-btn" id="pv-guard-go">${esc(t("preview.guard.go"))}</button>`;
      lastSvg = "";
      showNode(node);
      toolsVisible(false);
      const go = $("#pv-guard-go");
      if (go) {
        go.addEventListener("click", () => {
          forceRender = true;
          renderActive().finally(() => { forceRender = false; });
        });
      }
      return;
    }

    // 老文件（记过色系但正文还没有块）先补写进缓冲区，再走正常渲染
    if (await migratePalette(d)) return;
    // 配色已经在正文里（选色系时写进去的），渲染就是照正文来
    const paintBody = body;

    const mine = ++renderToken;
    // 同一份文档的重渲染（敲字、换主题、切视图模式）**不清舞台**：清一次就闪一次
    // 加载占位，等于把用户的缩放与位置抹掉。只有这份文档还没挂上图时才显示占位。
    if (mountedDoc !== d.id) {
      showLoading();
      toolsVisible(false);
    }
    try {
      let svgText;
      if (d.format === "mermaid") {
        svgText = await renderMermaid(paintBody, mine, d);
      } else if (d.format === "dot") {
        svgText = await renderDot(paintBody, d.layout || "dot", d);
      } else if (d.format === "d2") {
        svgText = await renderD2(paintBody, d.layout || "dagre", d);
      } else if (d.format === "plantuml") {
        svgText = await renderPlantUml(paintBody, d);
      } else {
        throw new Error(t("preview.noRender", { msg: d.format }));
      }
      if (mine !== renderToken) return;
      mountSvg(svgText, d);
      // 渲染成功 → 清掉上一轮可能留下的源码行内错误标记
      if (DGM.editor && DGM.editor.clearError) DGM.editor.clearError();
    } catch (err) {
      if (mine !== renderToken) return;
      // D2 / PlantUML 抛的是 JSON 数组串（行列号在 text/errmsg 里），通用解析认不出来，先单独试一次；
      // mermaid 优先读错误对象上的结构化行列（hash.loc / hash.line），比正则扫文本可靠。
      const rawMsg = err && err.message ? err.message : err;
      const structured =
        d.format === "d2" && DGM.d2 ? DGM.d2.describeError(rawMsg)
        : d.format === "plantuml" && DGM.plantuml ? DGM.plantuml.describeError(rawMsg)
        : null;
      const described =
        structured ? describeD2(structured)
        : d.format === "mermaid" ? describeMermaid(err)
        : describeError(rawMsg);
      errorBox(described.text, described.line ? { line: described.line, col: described.col || 1 } : null);
      toolsVisible(false);
      if (DGM.status) DGM.status(described.text, "err");
      if (described.line) {
        state.refreshIssues(d.id);
        // 源码窗口行内标记（M3）：编辑器在就画，不在（预览模式）就留给 jump 按钮的跳转
        if (DGM.editor && DGM.editor.markError) DGM.editor.markError(described.line, described.col || 1);
      }
      emitRenderError(d, described, err);
    }
  }

  /** 对外播报一次渲染失败。
   *
   *  消费者是 AI 的「渲染校验回环」（`ui/js/ai.js`）：它拿这份载荷去组装第二次请求，
   *  把报错回喂模型修正一次。所以 **`raw` 必须是上游原文** —— `described.text` 是给
   *  人看的中文 UI 串（里面还塞了 `preview.noRender` 的包装文案与本地化行号措辞），
   *  喂模型会把真正有用的语法信息淹没掉。
   */
  function emitRenderError(d, described, err) {
    DGM.bus.emit("doc:render-error", {
      docId: d.id,
      format: d.format,
      line: described.line || 0,
      col: described.col || 0,
      // 个别引擎抛的是非 Error 对象，退化成字符串；截断避免把整篇栈塞进请求
      raw: String((err && err.message) || err || "").slice(0, 800),
    });
  }

  /** Mermaid ELK 布局引擎（懒加载随包离线 bundle，模式与 DGM.d2 一致）。
   *
   *  资产在 `/mermaid-elk/mermaid-layout-elk.esm.js`（crates/assets 的第六个挂载点），
   *  **故意不进 `ui/vendor/`**：`build.frontendDist = "../ui"` 会把 ui 再嵌进 exe 一份。
   *  单例懒加载：第一次渲染 Mermaid（或启动预热、点开布局菜单）才 `import()`，注册进
   *  mermaid 后复用。失败不缓存 —— 资产可能刚被取资产脚本补齐，下次还能重试。
   */
  let elkPromise = null;
  let elkReady = false;

  function elkLoaded() {
    return elkReady;
  }

  function loadElk() {
    if (elkReady) return Promise.resolve(true);
    if (!elkPromise) {
      elkPromise = import("/mermaid-elk/mermaid-layout-elk.esm.js")
        .then((m) => {
          if (typeof window.mermaid.registerLayoutLoaders !== "function") {
            throw new Error("mermaid.registerLayoutLoaders is not a function");
          }
          window.mermaid.registerLayoutLoaders(m.default);
          elkReady = true;
          return true;
        })
        .catch((err) => {
          elkPromise = null;
          throw new Error(t("preview.elk.unavailable", { msg: (err && err.message) || String(err) }));
        });
    }
    return elkPromise;
  }

  /** 预热 Mermaid 的 ELK 离线包：3.11.3 起 elk 是 Mermaid 的默认布局，所以 main.js 启动
   *  3 秒后就后台加载一次（每次打开 Mermaid 都要用）。失败静默 —— 启动预热不该弹错
   *  （与 `DGM.d2.warmup` 同一套约定）。 */
  function warmElk() {
    loadElk().catch(() => {});
  }

  /** 全局默认图表字号（px）；`0` = 不干预，按文档/格式自己的字号。 */
  function globalFontSize() {
    const e = (state.settings && state.settings.editor) || {};
    const n = Number(e.diagram_font_size) || 0;
    return n > 0 ? Math.min(48, n) : 0;
  }

  /** 这份文档实际使用的字号：文档级 > 设置里的全局默认（`0` = 不干预）。 */
  function diagramFontSize(d) {
    const own = d && typeof d.font_size === "number" ? d.font_size : null;
    if (own !== null) return own > 0 ? Math.min(48, own) : 0;
    return globalFontSize();
  }

  /** 找 DOT 第一个块起始 `{`：跳过字符串、行注释与块注释。 */
  function firstDotBrace(src) {
    let i = 0;
    let lineStart = true; // `#` 只有行首才是注释
    while (i < src.length) {
      const c = src[i];
      if (c === '"') {
        i += 1;
        while (i < src.length) {
          if (src[i] === "\\") i += 2;
          else if (src[i++] === '"') break;
        }
        lineStart = false;
        continue;
      }
      if (c === "/" && src[i + 1] === "/") {
        while (i < src.length && src[i] !== "\n") i += 1;
        continue;
      }
      if (c === "/" && src[i + 1] === "*") {
        i += 2;
        while (i < src.length && !(src[i] === "*" && src[i + 1] === "/")) i += 1;
        i += 2;
        continue;
      }
      if (c === "#" && lineStart) {
        while (i < src.length && src[i] !== "\n") i += 1;
        continue;
      }
      if (c === "{") return i;
      lineStart = c === "\n";
      i += 1;
    }
    return -1;
  }

  /** 在**渲染副本**里给 DOT 注入默认字号；正文与导出源码都不变。 */
  function dotWithFontSize(body, n) {
    const at = firstDotBrace(body);
    if (at < 0) return body;
    const defs = `\n  graph [fontsize=${n}];\n  node [fontsize=${n}];\n  edge [fontsize=${n}];`;
    return body.slice(0, at + 1) + defs + body.slice(at + 1);
  }

  /**
   * D2 的 globs：给所有形状与连线标签一个默认字号；显式的 `style.font-size`
   * 比 glob 更具体，仍然优先（用户手写的字号不会被覆盖）。
   */
  function d2WithFontSize(body, n) {
    const globs = [
      `**.style.font-size: ${n}`,
      `(** -> **)[*].style.font-size: ${n}`,
      `(** -- **)[*].style.font-size: ${n}`,
      `(** <- **)[*].style.font-size: ${n}`,
    ].join("\n");
    return `${globs}\n${body}`;
  }

  async function renderMermaid(body, mine, d) {
    if (typeof window.mermaid === "undefined") throw new Error(t("preview.mermaidUnavailable"));
    const dark = document.documentElement.dataset.theme === "dark";
    // 泳道图（`swimlane-beta`）：**不能传顶层 layout**。
    // mermaid 的配置里泳道布局是每图默认（`swimlane.layout = "swimlane"`），
    // 顶层 `layout: "elk" | "dagre"` 会把它压回普通流程图 —— 实测同一份源码
    // 传了 layout 之后泳道数从 2 变成 0（节点还在，边框和泳道名全没了）。
    const swimlane = state.isSwimlaneDoc(d);
    // 脑图（`mindmap`）：同理，**不能传顶层 layout**。mermaid 12 的 mindmap db 只有在
    // 用户没有显式设置 layout 时才用它的默认 `cose-bilkent`（见 mindmap 的 getData）；
    // 应用默认的 elk 一传进来就被当成用户显式选择 —— ELK 渲染器在脑图数据上直接抛
    // `Cannot read properties of null (reading 're')`（12.2.0 + layout-elk 1.0.1 实测）。
    const mindmap = state.isMindmapDoc(d);
    // 架构图（`architecture-beta`）：布局是它自己的 fcose 力导向，**顶层 layout 对它无效**
    // （elk / dagre / 不传，节点坐标完全一致）。这里不传是为了不依赖"它会忽略"这个细节，
    // 顶栏也不再显示对这个图没有任何作用的布局开关。
    const architecture = state.isArchitectureDoc(d);
    // 外观（look）：文档级 > 设置默认 > 不干预。「auto」与未设置都交给 Mermaid 内建默认
    // （12 的流程图 = neo + redux-color 主题，与 mermaid.live 对齐）。
    const setLookPref = state.settings && state.settings.mermaid && state.settings.mermaid.look;
    let look = d.look && d.look !== "auto" ? d.look : setLookPref && setLookPref !== "auto" ? setLookPref : null;
    // 布局：文档级（Rust 侧按注册表校验过；没记过就取注册表的第一个 —— Mermaid 是 elk）。
    // elk 需要离线包，加载失败回退 dagre 而不是报错断流。
    // 泳道图、脑图与架构图的布局由 mermaid 自己决定，不能走这条（见上面三个 const 的注释）。
    const fmt = state.docFmt(d);
    let layout = swimlane || mindmap || architecture ? null : d.layout && fmt.layouts && fmt.layouts.includes(d.layout) ? d.layout : fmt.layouts[0] || null;
    if (layout === "elk") {
      try {
        await loadElk();
      } catch (e) {
        if (DGM.status) DGM.status(t("preview.elk.fallback", { msg: e.message }), "warn");
        layout = "dagre";
      }
    }
    const fontPx = diagramFontSize(d);
    window.mermaid.initialize({
      startOnLoad: false,
      securityLevel: "strict",
      theme: dark ? "dark" : "default",
      // 统一字号：只影响这次渲染，不改正文；文档里的 init 指令优先级更高。
      ...(fontPx ? { themeVariables: { fontSize: `${fontPx}px` } } : {}),
      // Mermaid 12.2.0 的 line-hops（交叉处跳线）后处理会把经过交叉点的边重写成
      // `stroke-dasharray: 0 0 <len> <marker>`，**连 linkStyle 里的 stroke-dasharray
      // 一起覆盖** —— 用户 2026-10-27 报的就是这个：`-.->` 的边被画成实线。
      // 交叉跳线只是装饰，虚线的语义不能丢；上游修好之前先关掉它。
      elk: { lineHops: false },
      ...(look ? { look } : {}),
      // 显式钉住泳道布局：即使别处（比如设置里的默认）写了顶层 layout，这一层也赢。
      ...(swimlane ? { swimlane: { layout: "swimlane" } } : layout ? { layout } : {}),
    });
    if (typeof window.mermaid.parse === "function") await window.mermaid.parse(body);
    const out = await window.mermaid.render(`dgm-${mine}`, body);
    return withUniformFont(out.svg, `dgm-${mine}`, fontPx, body);
  }

  /**
   * 把「统一字号」补进渲染结果。
   *
   * 为什么不能只靠 `themeVariables.fontSize`：Mermaid 12 里只有一部分图类型
   * （flowchart / class / state / mindmap / architecture / journey / timeline /
   * block / kanban …）让文本继承根字号；sequence、gantt、pie、quadrant、sankey、
   * xychart、packet、ER 的边标签等把字号写死在自己的 `<style>` 或内联属性里
   * （实测：设置 30px 后它们仍停在 10–25px）。用户看到的就是「有时生效、有时不生效」。
   *
   * 做法：按 `px / 16`（Mermaid 主题的基准字号）**等比放大渲染结果里所有绝对字号**，
   * 再把根字号钉到 `px`。这样主标签正好等于设置值，轴刻度/表头这类次级文字
   * 保持原有大小关系（不会像「一律 30px」那样把甘特图日期轴挤到一起）。
   * 只改这一次的 SVG，不碰正文；源码里显式写了字号（init 指令 / classDef /
   * style / themeCSS）时整段跳过 —— 与发布说明的「源码写死的字号始终优先」一致。
   */
  function withUniformFont(svg, id, px, body) {
    if (!px || SRC_FONT_RE.test(body)) return svg;
    const k = px / MERMAID_BASE_FONT;
    // 已经是目标字号的值（themeVariables.fontSize 已经改到的主标签/根字号）原样保留，
    // 只放大引擎写死的次级字号 —— 否则会二次缩放（30px 再乘 30/16 = 56.25px）。
    const scaled = (v) => (Math.abs(Number(v) - px) < 0.01 ? Number(v) : Math.round(Number(v) * k * 100) / 100);
    const scalePx = (v) => `${scaled(v)}px`;
    const scaleDecl = (css) => css.replace(/font-size\s*:\s*([0-9.]+)px/gi, (m, v) => `font-size: ${scalePx(v)}`);
    // 只动样式块、内联样式与 font-size 呈现属性；正文文本里的同名字样不碰。
    svg = svg.replace(/(<style\b[^>]*>)([\s\S]*?)(<\/style>)/gi, (m, open, css, close) => open + scaleDecl(css) + close);
    svg = svg.replace(/(\bstyle=")([^"]*)(")/gi, (m, open, decl, close) => open + scaleDecl(decl) + close);
    svg = svg.replace(/(\bfont-size=")([0-9.]+)(px)?(")/gi,
      (m, open, v, unit, close) => open + String(scaled(v)) + close);
    const at = svg.lastIndexOf("</svg>");
    return at < 0 ? svg : svg.slice(0, at) + `<style>#${id}{font-size:${px}px}</style>` + svg.slice(at);
  }

  /** Mermaid 主题的基准字号（`#id{…font-size:16px}`）。 */
  const MERMAID_BASE_FONT = 16;
  /** 源码自己声明过字号（含 Mermaid 的 init/classDef/themeCSS）⇒ 统一字号让位。 */
  const SRC_FONT_RE = /font-?size|themecss/i;

  async function renderDot(body, engine, d) {
    if (!window.DGMGraphviz) {
      if (window.DGMGraphvizReady) {
        try {
          await window.DGMGraphvizReady;
        } catch (e) {
          /* 落到下面的不可用提示 */
        }
      }
    }
    // 报错必须带上**真实原因**：这句文案以前是写死的「ES 模块在 file:// 下被拦截」，
    // 于是「加载器把 vendor 路径解析错了」这种完全无关的故障也被讲成 file:// 问题 ——
    // 诊断被文案带跑（3.5.2–3.6.0 的 DOT 预览就是这么误导的）。
    if (!window.DGMGraphviz) {
      throw new Error(
        t("preview.graphviz.unavailable", { msg: window.DGMGraphvizError || t("preview.graphviz.noLoader") })
      );
    }
    const fs = diagramFontSize(d);
    return window.DGMGraphviz.layout(fs ? dotWithFontSize(body, fs) : body, "svg", engine, {});
  }

  /**
   * D2：页内 wasm（`DGM.d2` 管单例与懒加载，这里只管加载态与产物）。
   *
   * 首次编译要几秒（11MB 的 wasm 要先解压实例化），期间把状态栏说清楚 ——
   * 不然看起来就是卡死。之后就复用实例（~30ms）。
   */
  async function renderD2(body, engine, d) {
    if (!DGM.d2) throw new Error(t("preview.d2.unavailable", { msg: t("preview.d2.notLoaded") }));
    if (!DGM.d2.isReady()) {
      showLoading();
      setSub(t("preview.d2.init"));
    }
    const fs = diagramFontSize(d);
    return DGM.d2.renderSvg(fs ? d2WithFontSize(body, fs) : body, engine);
  }

  /**
   * PlantUML：页内渲染（`DGM.plantuml` 管单例与懒加载，这里只管加载态与产物）。
   *
   * spike 实测冷启动 ~0.7–0.9s（TeaVM JS + Graphviz WASM 初始化），热态 ~20ms。
   * 错误图不挂舞台：DGM.plantuml 把 `[From textarea (line N)]` 抽成结构化错误抛出，
   * 走上面与 D2 相同的 describeError 管线。
   *
   * 统一字号：PlantUML 的 skinparam 是**后写的覆盖先写的**，注入默认值会把用户
   * 手写的字号盖掉 —— 所以源码里已有 defaultFontSize 时整体让位（同 SRC_FONT_RE 哲学）。
   * 注入点在 @startuml 之后（错误行号因此 +1，见下方偏移修正）。
   */
  async function renderPlantUml(body, d) {
    if (!DGM.plantuml) throw new Error(t("preview.plantuml.unavailable", { msg: t("preview.plantuml.notLoaded") }));
    if (!DGM.plantuml.isReady()) {
      showLoading();
      setSub(t("preview.plantuml.init"));
    }
    const fs = diagramFontSize(d);
    const inject = fs && !/skinparam\s+defaultFontSize/i.test(body) && /@startuml/i.test(body);
    const paint = inject ? body.replace(/@startuml[^\n]*\n/i, (m) => `${m}skinparam defaultFontSize ${fs}\n`) : body;
    try {
      return await DGM.plantuml.renderSvg(paint);
    } catch (err) {
      // 注入行让错误行号整体 +1：还原到用户源码的真实行
      if (inject && DGM.plantuml.describeError) {
        const e = DGM.plantuml.describeError(err && err.message ? err.message : err);
        if (e && e.line > 1) {
          throw new Error(JSON.stringify([{ line: e.line - 1, col: e.col, text: e.text }]));
        }
      }
      throw err;
    }
  }

  /** D2 的解析结果 → 与其它格式同一套报错面板文案（行号在前，用户能直接对到源码）。 */
  function describeD2(e) {
    if (!e.line) return { line: 0, text: e.text };
    return {
      line: e.line,
      text: t("preview.noRender", { msg: t("common.line") + " " + e.line + "：" + e.text }),
    };
  }

  /** 可内联的 data: 图片类型。**故意不含 `image/svg+xml`** —— 那又是一层可执行载体。 */
  const SAFE_DATA_URL = /^data:image\/(png|jpe?g|gif|webp);base64,/i;

  /**
   * 一个 URL 属性值能不能留在挂载进外壳页的 SVG 里（审计 2026-11-03 H-1）。
   *
   * **必须是白名单，不能是黑名单**：原来写的是 `/^\s*javascript:/i`，只容忍**前导**空白，
   * 而 WHATWG 解析 URL 时会先删掉**任意位置**的 TAB / LF / CR 再判 scheme ——
   * `jav&#x9;ascript:…` 因此既躲过正则、又被浏览器解析成 `javascript:`。
   * 实测（真 Chromium + 仓库自带的 graphviz 16.1.0）：DOT 里写
   * `a [URL="jav<TAB>ascript:…"]` → graphviz 原样透传 → 旧消毒器放行 → 点一下即执行。
   * 所以判据只有一个：**自己按同样规则解析出协议，再对照白名单**。
   */
  function svgUrlIsSafe(value) {
    const raw = String(value == null ? "" : value);
    // 与 WHATWG 同口径：先删掉控制字符与空格，再判协议
    const s = raw.replace(/[\u0000-\u0020]/g, "");
    if (!s) return true; // 空值无害
    if (s.charAt(0) === "#") return true; // 文档内引用（marker / clipPath / 渐变 / use）
    if (SAFE_DATA_URL.test(s)) return true;
    let u;
    try {
      u = new URL(s, document.baseURI);
    } catch {
      return false; // 解析不出来的一律不留
    }
    if (u.protocol === "blob:") return true;
    // 同源 http(s)：离线应用里它只会打回 dgm 协议自身（那边已有独立的路径守卫）
    if ((u.protocol === "http:" || u.protocol === "https:") && u.origin === location.origin) return true;
    return false; // javascript: / vbscript: / data:text/html / 跨源外链，一律拒
  }

  /**
   * CSS 里的 `url()` 与 `@import` 同样能外带数据（挂进外壳页的 `<style>` 作用于**整个文档**，
   * CSS 不隔离），所以只放行与上面同一套白名单（审计 2026-11-03 H-2）。
   * mermaid / D2 合法产出的 `<style>` 不能一删了之 —— 那会连配色和线型一起丢掉。
   */
  function scrubCss(css) {
    let out = String(css == null ? "" : css).replace(/@import[^;]*;?/gi, " ");
    out = out.replace(/url\(\s*(['"]?)([^'")]*)\1\s*\)/gi, (whole, _q, inner) =>
      svgUrlIsSafe(inner) ? whole : "none",
    );
    return out;
  }

  /**
   * 渲染引擎的 SVG 产物进舞台前先消毒（审计 F-2a：第二道防线）。
   *
   * mermaid 有 securityLevel:"strict" 兜着，graphviz / D2 的 wasm 输出依赖上游
   * 自己的转义纪律；而 innerHTML 插入的 SVG 里**事件属性是会执行的**。
   * 用 <template> 承接：模板内容是惰性的（脚本不执行、事件不触发），
   * 且 HTML 解析对 mermaid 标签里未闭合的 `<br>` 宽容（XML 解析会直接 parsererror，
   * 见 pngDataUrl 的注释），消毒完再把 <svg> 摘出来挂载。
   *
   * 三道处理（2026-11-03 审计把前两道都补全了）：
   * 1. **拔元素**：可执行/可加载的，外加 **SMIL 动画元素** —— `<set>`/`<animate>` 改的是
   *    href 的**动画值**，`getAttribute` 永远读不到，所以任何"扫描属性值"的消毒器都拦不住它
   *    （实测三种形态点击全部执行）。图表渲染不需要 SMIL，整类移除。
   * 2. **扫属性**：`on*` 全删；URL 属性走 `svgUrlIsSafe` 白名单。
   *    注意扫描范围要**含 `<svg>` 根元素自身**（`querySelectorAll("*")` 不含它，
   *    而 `<svg onload=…>` 是真会执行的）。
   * 3. **洗 CSS**：`<style>` 的文本与行内 `style` 属性都过 `scrubCss`。
   */
  function sanitizeSvgNode(svgText) {
    const tpl = document.createElement("template");
    tpl.innerHTML = String(svgText);
    const root = tpl.content.querySelector("svg");
    if (!root) return null;
    // 可执行/可加载的元素整棵拔掉（script 选择器覆盖任意深度，含 foreignObject 内）。
    // foreignObject 本身要留：mermaid 的 htmlLabels 靠它，删了标签就没了。
    root
      .querySelectorAll(
        "script, iframe, object, embed, link, base, animate, set, animateTransform, animateMotion",
      )
      .forEach((n) => n.remove());
    const all = [root, ...root.querySelectorAll("*")];
    for (const n of all) {
      for (const attr of Array.from(n.attributes || [])) {
        const name = attr.name.toLowerCase();
        if (name.startsWith("on")) {
          n.removeAttribute(attr.name);
        } else if (name === "href" || name === "xlink:href" || name === "src") {
          if (!svgUrlIsSafe(attr.value)) n.removeAttribute(attr.name);
        } else if (name === "style") {
          n.setAttribute(attr.name, scrubCss(attr.value));
        }
      }
    }
    root.querySelectorAll("style").forEach((s) => {
      s.textContent = scrubCss(s.textContent);
    });
    return root;
  }

  function mountSvg(svgText, d) {
    const { stage } = nodes();
    if (!stage) return;
    const sanitized = sanitizeSvgNode(svgText);
    if (!sanitized) {
      errorBox(t("preview.noRender", { msg: "svg" }));
      toolsVisible(false);
      return;
    }
    stage.dataset.engine = d.format;
    stage.innerHTML = "";
    stage.appendChild(sanitized);
    const svg = stage.querySelector("svg");
    if (svg) normalizeSvg(svg);
    // 鹰眼从当前渲染出的 SVG 取结构轮廓（不重跑引擎、不依赖源文格式）
    if (svg && DGM.minimap) DGM.minimap.setText(svg, { scale: view.scale, x: view.x, y: view.y });
    // 导出（SVG 文件 / 位图栅格化的兜底）拿的是消毒后的这份；没挂上图就清空，别把上一份的留给人导出
    lastSvg = svg ? new XMLSerializer().serializeToString(svg) : "";
    mountedDoc = d.id;
    setPannable(true);
    toolsVisible(true);
    if (d.format === "dot") setSub(t("preview.dot.layout", { layout: d.layout || "dot" }));
    // PlantUML 没有外部布局开关（引擎选择是源码内 pragma）——副标题保留引擎初始化文案，
    // 不被 mountSvg 开头的 remoteOff 覆盖成空白（与泳道/脑图同一理由：别让人以为控件丢了）。
    if (d.format === "plantuml") setSub(t("preview.plantuml.sub"));
    // 泳道图的布局是固定的（`swimlane`），顶栏没有布局按钮 —— 用副标题说明它是什么，
    // 别让人以为"布局控件丢了"。
    if (d.format === "mermaid" && state.isSwimlaneDoc(d)) setSub(t("preview.swimlane"));
    // 脑图同理：顶栏没有布局按钮（固定 cose-bilkent），副标题说明，别让人以为控件丢了。
    if (d.format === "mermaid" && state.isMindmapDoc(d)) setSub(t("preview.mindmap"));
    // 架构图同理：布局固定为 mermaid 自带的 fcose，顶栏不显示布局开关。
    if (d.format === "mermaid" && state.isArchitectureDoc(d)) setSub(t("preview.architecture"));
    if (d.format === "d2") {
      // 有 `layers:` 的文档 D2 只渲染 root 板（输出可能是空图）—— 必须说清，否则像坏了。
      // 板切换器按方案不做；提示只在**每份文档第一次**挂图时发一条，免得刷满输出面板。
      const n = DGM.d2 ? DGM.d2.boardCount(d.body || "") : 0;
      const layoutText = t("preview.d2.layout", { layout: d.layout || "dagre" });
      setSub(n ? layoutText + " · " + t("preview.d2.boards", { n }) : layoutText);
      if (n && !notedBoards.has(d.id)) {
        notedBoards.add(d.id);
        state.pushOutput(t("preview.d2.boards", { n }), "warn");
      }
    }
    // 自动适应**只在这份文档第一次挂上时**做一次（初始化）—— 此后一律保留用户自己
    // 调过的缩放与位置。要重新适应就点「适应视图」（Ctrl+0 / 工具条 / 双击画布）。
    apply(); // 先把用户的视口还回去（占位内容期间 DOM 上是归零的）
    if (fittedFor !== d.id) fit();
  }

  /* ------------------------------------------------------------------ 画布型承载 */

  /**
   * 画布型格式（drawio / Excalidraw）。
   *
   * 承载面由 `DGM.canvas` 管（同源 iframe），它负责「画布 ↔ 正文」的搬运；
   * 这里只做三件事：切可见面、把工具条摆到画布该有的位置、把缩放的读数接上。
   */
  function renderCanvas(d, fmt) {
    nodes();
    const { stage, viewport } = nodes();
    const host = DGM.canvas;

    // 承载页没接上（理论上不会发生）：如实说不支持，不给一个假的编辑面
    if (!host || !host.supports(d.format) || !host.show(d)) {
      canvasMode = false;
      if (stage) stage.hidden = false;
      if (viewport) viewport.classList.remove("is-canvas-host");
      note(t("preview.canvas.noHost", { name: fmt.name, id: d.format }));
      toolsVisible(false);
      return;
    }

    canvasMode = true;
    lastFormat = d.format;
    lastSvg = "";
    if (DGM.minimap) DGM.minimap.setCanvas(d.format);

    // 让承载面铺满：SVG 舞台收起来，容器不再居中/滚动（画布自己管视口）
    if (stage) stage.hidden = true;
    if (viewport) viewport.classList.add("is-canvas-host");

    setSub(t("preview.canvas.sub", { name: fmt.name }));
    toolsVisible(true);
    // 首次挂上/切回本份文档时先适应一次（与文本预览同一套初始化语义）；用户之后
    // 自己调过的缩放/位置由 `fittedFor` 保护，不会每次重渲染都被拉回。
    if (fittedFor !== d.id) fitCanvasWhenReady(d.id);
    const ct = $("#canvas-tools");
    // 画布自带工具栏，本站的浮动工具条往上让一让
    if (ct) ct.classList.add("is-canvas");
  }

  /* ------------------------------------------------------------------ 头部 / 工具 */

  function setSub(text) {
    const n = $("#preview-sub");
    if (n) n.textContent = text || "";
  }

  function toolsVisible(on) {
    const ct = $("#canvas-tools");
    if (ct) ct.hidden = !on;
    const zp = $(".zoom-pill");
    if (zp) zp.hidden = !on;
    if (!on && DGM.minimap) DGM.minimap.clear();
    // 复制/导出/鹰眼开关都在预览顶栏，可见性跟缩放一致：没有可渲染内容就藏起来
    for (const id of ["#btn-copy-img", "#btn-export", "#btn-minimap"]) {
      const n = $(id);
      if (n) n.hidden = !on;
    }
  }

  /* ------------------------------------------------------------------ 位图导出 */

  /** 导出画布的硬上限（真机实测 WebView2/Chromium）：**面积 ≤ 2^28 px、单边 ≤ 65535**。
   *
   * 超限时 `drawImage` **静默不画**、`toDataURL` 交回一张空图 —— 用户看到的就是
   * "导出的图是空白"。实测（2026-10-19，本机 WebView2）：
   * `16384²` = 268,435,456 ✓ 能画；`20000²` ✗ 空白；`65535×4000` ✓；`100000×1000` ✗。
   * 所以两条都要守：面积是主约束，单边兜底（长条形图不该被单边卡住）。
   */
  const MAX_CANVAS_AREA = 268435456; // 2^28
  const MAX_CANVAS_SIDE = 65535;

  /** 把"想要的倍率"压到上限以内（面积为主、单边兜底）。`capped` = 压过了。 */
  function fitExportScale(w, h, want) {
    if (!(w > 0) || !(h > 0)) return { scale: want, capped: false };
    const bySide = Math.min(MAX_CANVAS_SIDE / w, MAX_CANVAS_SIDE / h);
    const byArea = Math.sqrt(MAX_CANVAS_AREA / (w * h));
    const scale = Math.min(want, bySide, byArea);
    return { scale, capped: scale < want - 1e-6 };
  }

  /** 导出位图的底色：与预览同源（`--canvas-bg`）。
   *
   * 不填底色的 PNG/DIB 是**全透明**的 —— 暗色主题（浅色笔画、深色底）导出来就是
   * "透明底 + 浅灰线条"，在任何白色看图器里几乎一片空白（2026-10-19 用户报的
   * "导出是空白"正是这一条 + 上面那个尺寸上限）。这里按用户眼前所见填底色。
   */
  function exportBg() {
    const pane = document.querySelector(".pane-preview");
    const c = pane ? getComputedStyle(pane).backgroundColor : "";
    if (c && c !== "transparent" && !/rgba\(0, 0, 0, 0\)/.test(c)) return c;
    return getComputedStyle(document.body).backgroundColor || "#ffffff";
  }

  function exportScale(svg) {
    const n = svg.querySelectorAll("g.node, g.cluster").length;
    const e = svg.querySelectorAll("g.edge, .edgePath, path.flowchart-link").length;
    const total = n + e;
    if (total <= 10) return 5;
    if (total <= 30) return 4;
    if (total <= 80) return 3;
    if (total <= 200) return 2;
    return 1.5;
  }

  function trimNum(v) {
    return String(Number(v.toFixed(2)));
  }

  /** 把当前预览栅格化成 PNG dataURL。
   *
   *  返回 `{ url, w, h, scale, want, capped }` —— 导出/复制两条路都用它，
   *  `capped` 让调用方**如实说出**"为什么不是自适应倍率"（被画布上限压过）。
   */
  async function pngDataUrl() {
    // 画布型：让承载页自己导出（drawio 的 export / Excalidraw 的 exportToBlob），
    // 本站只把 data URI 拿回来落盘
    if (canvasMode) {
      const data = await DGM.canvas.exportPng(lastFormat, 2, false);
      if (!data) throw new Error(t("exp.canvasFail"));
      return { url: data, w: 0, h: 0, scale: 2, want: 2, capped: false };
    }
    if (!lastSvg) throw new Error(t("exp.noContent"));
    // 优先克隆**活着的 SVG 节点**，而不是拿渲染时的原始文本重新过一遍 XML 解析。
    //
    // 坑：mermaid 的 htmlLabels 会把标签文本原样写进 <foreignObject>，正文里的
    // `<br>` 是未闭合的 HTML 形式。页面渲染没问题（innerHTML 是 HTML 解析，宽容），
    // 但 DOMParser 按 image/svg+xml 严格解析会直接 parsererror —— 之后拿 parsererror
    // 元素当 SVG 去加载，就是「位图栅格化失败」（用户标签里带 <br> 时必现）。
    // 挂在页面上的那份已经被浏览器解析成 DOM，XMLSerializer 从 DOM 产出的必然良构。
    const stage = nodes().stage;
    const live = stage ? stage.querySelector("svg") : null;
    const svg = live
      ? live.cloneNode(true)
      : new DOMParser().parseFromString(lastSvg, "image/svg+xml").documentElement;
    const { w, h } = svgSize(svg);
    const want = exportScale(svg);
    const { scale, capped } = fitExportScale(w, h, want);
    svg.setAttribute("width", String(w));
    svg.setAttribute("height", String(h));
    const text = new XMLSerializer().serializeToString(svg);
    const url = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(text)}`;
    const img = await new Promise((resolve, reject) => {
      const node = new Image();
      node.onload = () => resolve(node);
      node.onerror = () => reject(new Error(t("exp.rasterFail")));
      node.src = url;
    });
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(w * scale));
    canvas.height = Math.max(1, Math.round(h * scale));
    const ctx = canvas.getContext("2d");
    // 先铺底色：不铺就是"透明 PNG"（见 exportBg 的注释）
    ctx.fillStyle = exportBg();
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
    return { url: canvas.toDataURL("image/png"), w, h, scale, want, capped };
  }

  /** 倍率被画布上限压过时，把原因说清楚（状态栏 + 输出面板，不静默降级）。 */
  function noteScaleCap(png) {
    if (!png || !png.capped) return;
    const note = t("exp.scaleCapped", { got: trimNum(png.scale), want: trimNum(png.want) });
    DGM.status(note, "warn");
    state.pushOutput(note, "warn");
  }

  function stem() {
    const d = state.activeDoc();
    if (!d) return "diagram";
    return d.name.replace(/\.[^.]*$/, "") || "diagram";
  }

  function dataUrlToBase64(dataUrl) {
    const i = String(dataUrl).indexOf(",");
    return i >= 0 ? String(dataUrl).slice(i + 1) : String(dataUrl);
  }

  /** 保存对话框被取消时如实收场（审计 F-9：原兜底会把文件写进写死的开发路径）。 */
  function exportCancelled(kindLabel) {
    DGM.toast({ icon: "alert", title: kindLabel, sub: t("exp.cancelled"), warn: true });
  }

  async function exportPng() {
    try {
      const png = await pngDataUrl();
      let path = await DGM.ipc.dialog.pickSavePath({
        defaultPath: stem() + ".png",
        filters: [{ name: "PNG", extensions: ["png"] }],
      });
      if (!path) return exportCancelled(t("exp.png"));
      await state.exportWrite(path, dataUrlToBase64(png.url));
      state.pushOutput(t("exp.saved", { path }), "ok");
      DGM.toast({ icon: "download", title: t("exp.png"), sub: path });
      noteScaleCap(png);
    } catch (e) {
      DGM.toast({ icon: "alert", title: t("exp.png"), sub: (e && e.message) || String(e), warn: true });
    }
  }

  async function exportSvg() {
    // 承载协议没有 SVG 导出档（drawio 只给 XML / PNG）——如实说，别假装导了个空的
    if (canvasMode) {
      DGM.toast({ icon: "alert", title: t("exp.svg"), sub: t("exp.canvasNoSvg"), warn: true });
      return;
    }
    if (!lastSvg) {
      DGM.toast({ icon: "alert", title: t("exp.svg"), sub: t("exp.noContent"), warn: true });
      return;
    }
    try {
      let path = await DGM.ipc.dialog.pickSavePath({
        defaultPath: stem() + ".svg",
        filters: [{ name: "SVG", extensions: ["svg"] }],
      });
      if (!path) return exportCancelled(t("exp.svg"));
      const b64 = btoa(unescape(encodeURIComponent(lastSvg)));
      await state.exportWrite(path, b64);
      state.pushOutput(t("exp.saved", { path }), "ok");
      DGM.toast({ icon: "download", title: t("exp.svg"), sub: path });
    } catch (e) {
      DGM.toast({ icon: "alert", title: t("exp.svg"), sub: (e && e.message) || String(e), warn: true });
    }
  }

  async function copyImage() {
    try {
      const png = await pngDataUrl();
      const ok = await copyImageDataUrl(png.url);
      DGM.toast({ icon: "copy", title: t("exp.copy"), sub: ok ? "" : t("exp.copyFail") });
      noteScaleCap(png);
    } catch (e) {
      DGM.toast({ icon: "alert", title: t("exp.copy"), sub: (e && e.message) || String(e), warn: true });
    }
  }

  /**
   * 剪贴板写 PNG。
   *
   * 优先走**原生**（arboard，win32 剪贴板）：WebView2 的 `navigator.clipboard`
   * 在各版本上行为不一致，后台窗口甚至会直接拒写 —— 这条路赌不起。
   * 原生不可用（mock 模式）才落回浏览器 API，仍失败就如实返回 false。
   */
  async function copyImageDataUrl(dataUrl) {
    try {
      const ok = await DGM.ipc.invoke("clip_write_image", { base64: dataUrl });
      if (ok) return true;
    } catch (e) {
      /* mock / 命令不存在 → 落回浏览器 API */
    }
    try {
      if (navigator.clipboard && window.ClipboardItem) {
        const blob = await (await fetch(dataUrl)).blob();
        await navigator.clipboard.write([new ClipboardItem({ "image/png": blob })]);
        return true;
      }
    } catch (e) {
      /* 落到下面 */
    }
    return false;
  }

  /* ------------------------------------------------------------------ 手势 */

  function setupGestures() {
    const { viewport } = nodes();
    if (!viewport) return;
    viewport.addEventListener(
      "wheel",
      (e) => {
        if (!viewport.classList.contains("is-pannable")) return;
        e.preventDefault();
        if (e.ctrlKey || e.metaKey) {
          zoomBy(Math.exp(-e.deltaY * 0.0015), { x: e.clientX, y: e.clientY });
        } else if (e.shiftKey) {
          view.x -= e.deltaY;
          apply();
        } else {
          view.x -= e.deltaX;
          view.y -= e.deltaY;
          apply();
        }
      },
      { passive: false },
    );

    let drag = null;
    viewport.addEventListener("mousedown", (e) => {
      if (e.button !== 0 || !viewport.classList.contains("is-pannable")) return;
      drag = { x: e.clientX, y: e.clientY, ox: view.x, oy: view.y };
      viewport.classList.add("grabbing");
      e.preventDefault();
    });
    window.addEventListener("mousemove", (e) => {
      if (!drag) return;
      view.x = drag.ox + (e.clientX - drag.x);
      view.y = drag.oy + (e.clientY - drag.y);
      apply();
    });
    window.addEventListener("mouseup", () => {
      if (!drag) return;
      drag = null;
      viewport.classList.remove("grabbing");
    });
    viewport.addEventListener("dblclick", () => {
      if (viewport.classList.contains("is-pannable")) fit();
    });
  }

  /* ------------------------------------------------------------------ 绑定 */

  function bind() {
    const zo = $("#zoom-out");
    const zi = $("#zoom-in");
    const zf = $("#zoom-fit");
    if (zo) zo.addEventListener("click", () => zoomBy(1 / 1.2));
    if (zi) zi.addEventListener("click", () => zoomBy(1.2));
    if (zf) zf.addEventListener("click", fit);
    const bs = $("#btn-show-source");
    if (bs) bs.addEventListener("click", () => DGM.shell.setMode("source"));
    // 「解图」：预览顶栏的直接入口（菜单 / Ctrl+Shift+E / 命令面板 / 标签右键是另外几条）
    const bx = $("#btn-explain");
    if (bx) bx.addEventListener("click", () => DGM.ai.explain());
    // 「转换」唯一可见入口是标签条（#tab-convert），顶栏与状态栏不再放重复入口。
    const cp = $("#btn-copy-img");
    if (cp) cp.addEventListener("click", copyImage);
    const ex = $("#btn-export");
    if (ex) {
      ex.addEventListener("click", (e) => {
        // 同 shell.js::showPop 的约定：锚点要 stopPropagation，
        // 否则文档级"点外面就关"会在同一次点击里把刚弹出的导出菜单关掉。
        e.stopPropagation();
        const r = e.currentTarget.getBoundingClientRect();
        DGM.pop.show(
          [
            { label: t("exp.png"), icon: "download", act: "png" },
            { label: t("exp.svg"), icon: "download", act: "svg" },
            { sep: true },
            { label: t("exp.copy"), icon: "copy", act: "copy" },
          ],
          { x: r.left, y: r.bottom + 4, flip: 28 },
          (it) => {
            DGM.pop.hide();
            if (it.act === "png") exportPng();
            else if (it.act === "svg") exportSvg();
            else if (it.act === "copy") copyImage();
          },
        );
      });
    }
    setupGestures();
    watchViewportResize();
  }

  /* ------------------------------------------------------------------ 对外 */

  DGM.bus.on("doc:changed", schedule);
  // 主题 / Mermaid 外观 / 连线配色 / 语言变化要让预览重跑；但 `settings:changed`
  // 也会为纯视图偏好（例如鹰眼开关、字号）触发 —— 那些不该重排整张图。
  // 用一个“渲染相关设置”的签名挡住：签名没变就不 schedule。
  const renderSettingsKeyOf = (s) =>
    JSON.stringify([
      document.documentElement.dataset.theme || "",
      s && s.theme,
      s && s.mermaid,
      s && s.editor && s.editor.diagram_font_size,
      s && s.palette_edges,
      s && s.locale,
    ]);
  let renderSettingsKey = renderSettingsKeyOf(state.settings || {});
  DGM.bus.on("settings:changed", () => {
    const key = renderSettingsKeyOf(state.settings || {});
    if (key === renderSettingsKey) return;
    renderSettingsKey = key;
    schedule();
  });
  // 设置里改了 Mermaid 默认外观 → 顶栏按钮上的当前值要跟着变（渲染本身由上面的 schedule 兜住）
  DGM.bus.on("settings:changed", () => {
    optsKey = null;
    renderOpts(state.activeDoc());
  });

  /* ------------------------------------------------------------------ C3-2 引擎校验（前端真解析并入问题面板）
   * 把**随包引擎**的真实语法错误（行列 + 语义）并入问题面板，替代 lint.rs 的手写行扫描对
   * 精度的短板。只覆盖 Mermaid 与 DOT（C3 范围）。
   * - Mermaid：`window.mermaid.parse` 拒绝时抛的对象带结构化 `err.hash.loc`（三形态已由
   *   describeMermaid 解码，见上）——最难的「拿真实行列」这里已通。
   * - DOT：graphviz-wasm 无 parse-only API，`.layout` 解析错会抛文本
   *   `syntax error in line N …`，用 describeError 取行号。
   * 降级/代价护栏（C3-4 精神）：
   * - 引擎未加载（window.mermaid undefined / DGMGraphviz 缺）→ 返回 []（不假红）。
   * - 超大文档（≥5000 行，与 guard 对齐）不跑引擎校验——避免对万行 doc 做重 layout
   *   （那正是 C4-① 不想在主线程干的活），超大 doc 交给 Rust 扫描与 C4-③ 预警。
   * - 校验失败一律吞掉，不影响问题面板既有内容。
   */
  const ENGINE_LINT_MAX_LINES = 5000;

  async function mermaidLintIssues(body) {
    if (typeof window.mermaid === "undefined") return [];
    try {
      // 不在这里 initialize：初始化带主题/外观/布局，属于渲染路径（renderMermaid）的职责；
      // 校验只做 parse，复用当前配置，避免并发渲染时把全局配置改掉。
      await window.mermaid.parse(body);
      return [];
    } catch (err) {
      const d = DGM.preview.describeMermaid(err);
      if (!d || !d.line) return []; // 拿不到定位就不报（不假红）
      return [{
        severity: "error",
        line: d.line,
        column: d.col > 0 ? d.col : null,
        message: d.text,
        hint: t("lint.engineHint"),
      }];
    }
  }

  async function dotLintIssues(body, layout) {
    if (!window.DGMGraphviz) {
      if (!window.DGMGraphvizReady) return [];
      try { await window.DGMGraphvizReady; } catch (e) { return []; }
    }
    if (!window.DGMGraphviz) return [];
    try {
      await window.DGMGraphviz.layout(body, "svg", layout || "dot", {});
      return [];
    } catch (err) {
      const d = describeError(err && err.message ? err.message : err);
      if (!d || !d.line) return []; // graphviz 的文本若能解析出 `line N` 才报，否则不假红
      return [{
        severity: "error",
        line: d.line,
        column: null,
        message: d.text,
        hint: t("lint.engineHint"),
      }];
    }
  }

  DGM.engineLint = {
    /** 返回该文档的引擎侧 Issue[]（空 = 无引擎错误或引擎不可用）。大文档返回 []。 */
    async issues(d) {
      if (!d) return [];
      const body = (d.body || "").trim();
      if (!body) return [];
      switch (state.docFmt(d).id) {
        case "mermaid":
          return body.split("\n").length + 1 > ENGINE_LINT_MAX_LINES ? [] : mermaidLintIssues(body);
        case "dot":
          return body.split("\n").length + 1 > ENGINE_LINT_MAX_LINES ? [] : dotLintIssues(body, (d.layout) || "dot");
        default:
          return []; // D2/PlantUML/drawio/excalidraw 不属 C3 范围（渲染错误另走 markError 管线）
      }
    },
  };

  /** 鹰眼定位（文本型）：把内容坐标 (x,y) 移到视口正中。只改 view，不碰正文。 */
  function centerOnContent(x, y) {
    if (canvasMode) return false;
    const { viewport } = nodes();
    if (!viewport) return false;
    const rect = viewport.getBoundingClientRect();
    if (!rect.width || !rect.height) return false;
    const cx = Number(x);
    const cy = Number(y);
    if (!Number.isFinite(cx) || !Number.isFinite(cy)) return false;
    view.x = rect.width / 2 - cx * view.scale;
    view.y = rect.height / 2 - cy * view.scale;
    apply();
    return true;
  }

  DGM.preview = {
    render: renderActive,
    schedule,
    fit,
    centerOnContent,
    zoomIn: () => zoomBy(1.2),
    zoomOut: () => zoomBy(1 / 1.2),
    resetZoom: () => (canvasMode ? fit() : resetView()),
    hasContent: () => canvasMode || !!lastSvg,
    isCanvasFormat: () => canvasMode,
    canvasMode: () => canvasMode,
    pngDataUrl,
    fitExportScale,
    MAX_CANVAS_AREA,
    MAX_CANVAS_SIDE,
    describeError,
    describeMermaid,
    elkLoaded,
    warmElk,
    /** 选色系 ⇒ 写进正文（新建文档的默认配色也走这条）。 */
    applyScheme,
    /** 正文被别处替换过（AI/转换）之后，按这份文档的色系重新写入配色块。 */
    repaint: async (id) => {
      const d = state.doc(id);
      if (!d || !state.isTextDoc(d) || !state.schemeOf(d)) return false;
      await paintDoc(d, "only_uncolored", { hold: true }); // AI/转换的产物都不落盘，重排跟着不落盘
      return true;
    },
    effectiveLook: optsCurLook,
    /** 连线开关等"影响正文里色值"的变化：重排一次（写进正文）。 */
    reapplyPalette: async () => {
      const d = state.activeDoc();
      if (d && state.isTextDoc(d) && state.schemeOf(d) && hasPaletteBlock(d)) await paintDoc(d, "only_uncolored");
      else schedule();
    },
    exportPng,
    exportSvg,
    copyImage,
    bind,
    element: { get stage() { return stage; }, get viewport() { return viewport; } },
  };
})();
