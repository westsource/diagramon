/* 应用状态：设置、会话（打开的文档）、派生数据（问题/大纲/作用域）、本地日志与用量。
 *
 * 设计取向：
 *   - 一份真源 + 一个事件总线（DGM.bus）。谁改了状态谁 emit，视图订阅后自渲染。
 *   - 与 Rust 的交互全部经 DGM.ipc；字段名以 app-ipc 契约为准。
 *   - 布局开关这类「界面偏好」存在 settings.panels 里（Rust 是唯一持久化方），
 *     瞬态状态（缩放、命令面板开合等）留在 ui.*。
 */
window.DGM = window.DGM || {};
(function () {
  "use strict";

  const ipc = DGM.ipc;
  const t = (k, v) => DGM.i18n.t(k, v);

  /** 云网关模型在 `ai.default_model` 里的 id 前缀，与 Rust 的 `GATEWAY_MODEL_PREFIX` 同值。
   *  两边靠它把"这次对话走网关还是走本地 BYOK"分流（见 `commands.rs::resolve_target`）。 */
  const GW_PREFIX = "gw:";

  /* ------------------------------------------------------------------ 事件总线 */

  const handlers = new Map();
  function on(type, fn) {
    if (!handlers.has(type)) handlers.set(type, new Set());
    handlers.get(type).add(fn);
    return () => handlers.get(type).delete(fn);
  }
  function emit(type, data) {
    const set = handlers.get(type);
    if (!set) return;
    for (const fn of Array.from(set)) {
      try {
        fn(data);
      } catch (e) {
        console.error("[DGM] bus handler error (" + type + "):", e);
      }
    }
  }
  DGM.bus = { on, emit };

  /* ------------------------------------------------------------------ 状态 */

  const state = {
    appInfo: null,
    formats: {}, // id -> FormatInfo
    formatList: [],
    // 色系清单（app_info.palettes）；菜单/设置都吃这一份
    palettes: [],
    settings: null,
    docs: [],
    active: null,

    // 派生数据（按 docId 缓存）
    issuesByDoc: {},
    outlineByDoc: {},
    scopeByDoc: {},

    /* 工作区（真源在 Rust：结构对齐 app-ipc 的 WorkspaceInfo） */
    workspace: { root: null, name: "", tree: [], truncated: false, file_count: 0, dir_count: 0 },
    /** 外部改动与本地未保存撞上了，等着用户选 —— 每条 {path, docId, name} */
    conflicts: [],

    /* 长期记忆（真源在 Rust：结构对齐 app-ipc 的 MemoryList）。
       只有 `state: "confirmed"` 的条目会进 prompt；`pending` 是模型提取的候选，等用户确认。 */
    memory: { items: [], doc: "" },

    /* 全库搜索（结果由 Rust 经 search://hit 推进来） */
    search: {
      scope: "open", // workspace | open
      query: "",
      regex: false,
      caseSensitive: false,
      running: false,
      requestId: null,
      hits: [],
      done: null,
    },

    /* 云网关。账户与额度都是服务端给的；未登录就是未登录，不伪造（P6 原则）。
     *
     * **全客户端唯一的一份登录状态**：「账户」与「云端文档」只是它的两个视图，
     * 不各自另存副本 —— 否则"在两处登录、只有一处生效"这类 bug 会反复出现。
     * 令牌不在前端（在凭据库），所以"已登录"是事实陈述，不是页面能伪造的状态。 */
    cloud: {
      status: { signed_in: false, base_url: "", account: null },
      /* **"查过了吗"必须与"查完是未登录"分开**：`status.signed_in=false` 既可能是
       * 真未登录，也可能是"启动那一查还没回来"。界面拿它当未登录用，就会出现
       * "启动后得手点一下账户才变登录"（2026-10-15 用户报的）。 */
      checked: false,
      docs: null, // CloudDocList | null
      folders: null, // CloudFolderList | null
      loading: false,
      lastError: "",
    },

    /* 云网关的**可用模型别名**。这是**服务端事实**（按账号权益过滤后的结果），不是本地设置，
     * 所以登出必须整体清掉 —— 留着上一次账号的别名，用户点下去必然 401。
     * 与 `cloud` 分两块：云文档是"我的文件"，模型别名是"我能用哪些模型"，生命周期一样但用途无关。 */
    aiGateway: {
      models: [], // GatewayModel[]
      loading: false,
      lastError: "",
    },

    // 本地日志与用量。token 只累计**供应商实报**的（ai://done 的 usage_source），
    // 没回报的不估算 —— 本地估算和服务端实报混成一个数就没法对账了（P3 拍板）。
    logs: { output: [], convert: [] },
    usage: { calls: 0, reported: 0, prompt: 0, completion: 0, byModel: {} },

    // 瞬态界面状态
    ui: {
      zoom: 1,
      // 未显式选页签时按当前文档推导：有图 = 改图，无图 = 生图。
      // 不要在这里写死 "chat" —— 那会让“已经打开图后打开 AI”永远落在对话页。
      aiSending: false,
      aiIntentOverride: null,
      aiIntentResolved: "review",
      aiIntentConfidence: 0,
      aiIntentFallback: true,
      aiIntentReason: "",
      aiOutputFormat: "follow",
      // 识图对比最多 2 张；数组顺序就是上行顺序。
      aiAttachments: [],
      // 附加的外部文件（AI 上下文）：拖进来 / 手填路径 / 选择文件都进这里。
      // **瞬态**（不落盘）：路径与内容都跟这次会话强相关，重启后重新指定更诚实。
      aiContextFiles: [],
      // 原生拖放是否接上了（Tauri 的文件拖放事件）。自检钉它，防 API 漂了没人发现。
      aiDragDrop: false,
      // 整窗"拖进来就打开"是否接上了（与 aiDragDrop 同一条原生通道，落点分工）
      fileDrop: false,
      aiBusy: false,
      aiRequestId: null,
      zen: false,
      zenPrev: null,
      status: { text: "", kind: "" },
      dirtyPromptOpen: false,
      // 转换对话框的「用 ELK 重排」勾选：瞬态，不落盘。
      // 记住它只是免得每次转换都要重新勾 —— 它不是产品级偏好。
      convElk: false,
    },

    /* ---------------- 查询helpers ---------------- */
    fmtById(id) {
      return state.formats[id] || state.formatList[0] || { id, name: id, exts: ["." + id], surface: "text", split_view: true, ai: true, convert_to: [], layouts: [], note: "", default_body: "" };
    },
    doc(id) {
      const want = id == null ? state.active : id;
      return state.docs.find((d) => d.id === want) || null;
    },
    activeDoc() {
      return state.doc(state.active);
    },
    docFmt(doc) {
      // 没有文档时**固定按 Mermaid**（文本型）算：注册表的顺序是 UI 显示顺序
      // （2026-11-04 起 Mermaid 排第一，但它仍是显式写死而不是取 `formatList[0]` ——
      // 顺序是产品决定、还会再变，而"无文档时按文本型算"是**行为**，不该被一次排序改动带走）。
      return state.fmtById(doc ? doc.format : "mermaid");
    },
    isTextDoc(doc) {
      return state.docFmt(doc).surface === "text";
    },
    isCanvasDoc(doc) {
      return state.docFmt(doc).surface === "canvas";
    },
    /** Mermaid 正文的**首个有效头部关键字**（小写）；没有正文时返回 ""。
     *
     *  判断要跳过硬排在头部之前的东西：front matter（`---…---`）、`%%{init}%%` 指令
     *  （可以跨行）与 `%%` 注释。与 Rust 侧 `app_core::format::mermaid_is_swimlane`
     *  同一套跳过规则。
     */
    mermaidHeaderKeyword(body) {
      const lines = String(body || "").split(/\r?\n/);
      let frontMatter = false;
      let seenContent = false;
      let directive = false;
      for (const raw of lines) {
        const line = raw.replace(/^\uFEFF/, "").trim();
        if (directive) {
          if (line.includes("}%%")) directive = false;
          continue;
        }
        if (!line) continue;
        if (frontMatter) {
          if (line === "---") frontMatter = false;
          continue;
        }
        if (!seenContent && line === "---") {
          frontMatter = true;
          seenContent = true;
          continue;
        }
        if (line.startsWith("%%{")) {
          // 指令行也算"已经出现过内容"：front matter 只能在文件最开头。
          seenContent = true;
          if (!line.includes("}%%")) directive = true;
          continue;
        }
        if (line.startsWith("%%")) {
          seenContent = true;
          continue;
        }
        const kw = line.split(/\s+/)[0] || "";
        return kw.toLowerCase();
      }
      return "";
    },
    /** 这份文档是不是 **Mermaid 泳道图**（`swimlane-beta` 头部）。
     *
     *  泳道图与 flowchart 共用解析器，但布局是它自己的（`swimlane.layout = "swimlane"`）：
     *  顶层 `subgraph` 就是一条泳道。**顶层 `layout` 不能传** —— 传了（应用默认的 elk /
     *  dagre）会把泳道压回普通流程图，画面上一条泳道都没有（实测）。
     */
    mermaidIsSwimlane(body) {
      return state.mermaidHeaderKeyword(body) === "swimlane-beta";
    },
    /** 这份文档是不是 **Mermaid 脑图**（`mindmap` 头部）。
     *
     *  脑图同理：布局是它自己的 —— mermaid 12 的 mindmap db 在用户**没有显式**设置
     *  layout 时强制 `cose-bilkent`。顶层 `layout` 一旦传进来就会被当成用户显式选择，
     *  默认的 cose-bilkent 兜底随即失效：传 `elk` 时 ELK 渲染器在脑图数据上直接抛
     *  `Cannot read properties of null (reading 're')`（mermaid 12.2.0 + layout-elk
     *  1.0.1 实测）；传 `dagre` 虽能画，但脑图会被排成流程图的样子。
     */
    mermaidIsMindmap(body) {
      return state.mermaidHeaderKeyword(body) === "mindmap";
    },
    /** 这份文档是不是 **Mermaid 架构图**（`architecture-beta` 头部）。
     *
     *  架构图有自己的 fcose 力导向布局，**顶层 `layout` 对它无效**：同一份源码传
     *  `elk` / `dagre` / 不传，节点坐标完全一致（mermaid 12.2.0 实测）。因此不该给它
     *  提供"布局引擎"这个开关；前端传不传 layout 只是为了避免依赖"它会忽略"这个细节。
     */
    mermaidIsArchitecture(body) {
      return state.mermaidHeaderKeyword(body) === "architecture-beta";
    },
    isSwimlaneDoc(doc) {
      const d = doc || state.activeDoc();
      return !!d && d.format === "mermaid" && state.mermaidIsSwimlane(d.body);
    },
    isMindmapDoc(doc) {
      const d = doc || state.activeDoc();
      return !!d && d.format === "mermaid" && state.mermaidIsMindmap(d.body);
    },
    isArchitectureDoc(doc) {
      const d = doc || state.activeDoc();
      return !!d && d.format === "mermaid" && state.mermaidIsArchitecture(d.body);
    },
    /** 当前视图模式（画布型恒为 preview）。 */
    mode(doc) {
      const d = doc || state.activeDoc();
      if (!d) return "split";
      if (state.isCanvasDoc(d)) return "preview";
      if (d.view_mode === "source" || d.view_mode === "preview" || d.view_mode === "split") return d.view_mode;
      return (state.settings && state.settings.editor.default_view) || "split";
    },
    panels() {
      return (state.settings && state.settings.panels) || {};
    },
    ai() {
      return (state.settings && state.settings.ai) || { models: [], default_model: "" };
    },
    /** 云网关可用模型别名（未登录时恒为空 —— 服务端不给匿名账号别名）。 */
    gatewayModels() {
      return state.cloud.status.signed_in ? state.aiGateway.models || [] : [];
    },
    /** `ai.default_model` 里的网关标记，与 Rust 的 `GATEWAY_MODEL_PREFIX` 同值。 */
    isGatewayModel(id) {
      return String(id || "").startsWith(GW_PREFIX);
    },
    /** **合并后**的可选模型：网关在前、本地 BYOK 在后，各自带 `group` 标记。
     *
     *  两组形状刻意保持一致（id/name/group/has_key），这样两个选择器只需一次 map ——
     *  分组只决定"要不要画那条小标题"，不该让两处的取数逻辑分叉。 */
    modelChoices() {
      const rawGw = state.gatewayModels();
      // `auto` 是服务端保留别名（按 has_image 选档），不依赖模型目录里是否列出。
      const gwList = state.cloud.status.signed_in && !rawGw.some((m) => m.id === "auto")
        ? [...rawGw, { id: "auto", display_name: t("ai.model.auto"), supports_vision: true }]
        : rawGw;
      const gw = gwList.map((m) => ({
        id: GW_PREFIX + m.id,
        name: m.display_name || m.id,
        group: "gateway",
        has_key: true, // 凭据由客户端自己带（当前 access token），不存在"没填密钥"
        // 识图能力只有网关这一组能确知（服务端按别名给）；本地那组是 null = 不知道。
        // **null 与 false 必须分开**：本地模型画个"不支持识图"是我们在替用户下结论。
        vision: !!m.supports_vision,
      }));
      const providers = state.ai().providers || [];
      const byId = {};
      providers.forEach((p) => (byId[p.id] = p));
      // 本地模型**按供应商次序**排：设置页里上移/下移改的是 `ai.providers` 的数组序，
      // 而 `ai.models` 是"添加时的插入序"—— 直接按 models 排，用户排好的次序在下拉里不生效。
      // 找不到所属供应商的（供应商已被删）排在最后，仍然可见、可见即可删。
      const models = state.ai().models || [];
      const ordered = [];
      providers.forEach((p) => models.forEach((m) => m.provider_id === p.id && ordered.push(m)));
      models.forEach((m) => !byId[m.provider_id] && ordered.push(m));
      const local = ordered.map((m) => {
        const p = byId[m.provider_id];
        return {
          ...m,
          name: m.name || m.model,
          group: p ? "provider:" + p.id : "local",
          groupLabel: p ? p.name : t("ai.group.local"),
          has_key: p ? p.provider === "ollama" || p.has_key : !!m.has_key,
          vision: null,
        };
      });
      return gw.concat(local);
    },
    hasModels() {
      return state.modelChoices().length > 0;
    },
    currentModel() {
      const all = state.modelChoices();
      if (!all.length) return null;
      return all.find((m) => m.id === state.ai().default_model) || all[0];
    },
  };
  DGM.state = state;

  /* ------------------------------------------------------------------ 启动加载 */

  async function load() {
    state.appInfo = await ipc.invoke("app_info");
    state.formatList = (state.appInfo && state.appInfo.formats) || [];
    // 自动配色的色系清单同样由后端下发（真源 app-core::palette），前端不抄第二份
    state.palettes = (state.appInfo && state.appInfo.palettes) || [];
    state.formats = {};
    state.formatList.forEach((f) => (state.formats[f.id] = f));

    state.settings = await ipc.invoke("settings_get");
    // 一次性迁移：旧默认 split_src=46 归一成新默认 33。**只能在载入时做** ——
    // 放进 applyLayoutVars 会把用户真拖到 46% 的值也抹掉（探针实测）。
    if (state.settings && state.settings.panels && state.settings.panels.split_src === 46) {
      state.settings.panels.split_src = 33;
      ipc.invoke("settings_patch", { patch: { panels: { split_src: 33 } } }).catch(() => {});
    }
    // 搜索与转换中心已分别并入资源管理器和帮助菜单；旧持久化视图归一，避免侧栏空白。
    if (state.settings && state.settings.panels && ["search", "convert"].includes(state.settings.panels.sidebar_view)) {
      state.settings.panels.sidebar_view = "explorer";
      ipc.invoke("settings_patch", { patch: { panels: { sidebar_view: "explorer" } } }).catch(() => {});
    }
    const session = await ipc.invoke("session_get");
    state.docs = (session && session.docs) || [];
    state.active = session ? session.active : null;
    if (!state.active && state.docs.length) state.active = state.docs[0].id;

    await loadWorkspace();
    bindEvents();

    // 第二个实例的文件在"事件发出时前端还没订阅"的窗口里会丢（应用刚启动、更新后重启）。
    // Rust 端已把它入队；这里在订阅完成后取走补开。事件那一路已接的会按路径去重。
    // 只有桌面版有单实例入口；网页版没有这个命令，别去打后端。
    if (!ipc.isWeb) {
      try {
        const pending = await ipc.invoke("take_pending_opens");
        if (pending && pending.length) await openPaths(pending);
      } catch (e) {
        /* 老后端没有这个命令：事件那一路仍然工作 */
      }
    }
    applyThemeAttrs();
    emit("settings:changed");
    emit("session:changed");
  }

  /* ------------------------------------------------------------------ 事件订阅 */

  let eventsBound = false;
  function bindEvents() {
    if (eventsBound) return;
    eventsBound = true;

    // 工作区文件被外部改动：干净的直接重载，脏的挂起来问用户
    ipc.on("fs://changed", (list) => handleFsChanges(list));

    // 全库搜索（Rust 流式）
    ipc.on("search://hit", (hit) => {
      if (!hit) return;
      state.search.hits.push(hit);
      emit("search:changed");
    });
    ipc.on("search://done", (done) => {
      state.search.running = false;
      state.search.done = done || null;
      state.search.requestId = null;
      emit("search:changed");
    });

    // autosave 落了盘：把标签页的脏标清掉
    ipc.on("doc://autosaved", (doc) => {
      if (!doc) return;
      upsertDoc(doc);
      emit("session:changed");
      setStatus(t("status.autosaved", { name: doc.name }), "ok");
    });

    // 托盘「退出」/ Alt+F4 / 系统关窗：有脏文档时后端先问这里，不直接退
    ipc.on("app://quit-requested", () => {
      if (DGM.shell && DGM.shell.quit) DGM.shell.quit();
    });

    // 第二个实例转交进来的文件（单实例）
    ipc.on("open://paths", (ev) => {
      const paths = (ev && ev.paths) || [];
      if (!paths.length) return;
      openPaths(paths).then(() => {
        if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();
        if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();
        refreshDerived(state.active);
      });
    });
  }

  /* ------------------------------------------------------------------ 工作区 */

  async function loadWorkspace() {
    try {
      const info = await ipc.invoke("workspace_get");
      applyWorkspace(info);
    } catch (e) {
      applyWorkspace(null);
    }
  }

  function applyWorkspace(info) {
    state.workspace = info && info.root
      ? info
      : { root: null, name: "", tree: [], truncated: false, file_count: 0, dir_count: 0 };
    state.search.scope = state.workspace.root ? "workspace" : "open";
    emit("workspace:changed");
  }

  /** 打开一个目录（不传就弹系统目录选择框）。 */
  async function openFolder(path) {
    let dir = path || "";
    if (!dir) {
      const picked = await ipc.dialog.pickPaths({ directory: true, multiple: false });
      dir = (picked && picked[0]) || "";
    }
    if (!dir && ipc.isMock) dir = "E:/OpenCode/diagramon/docs"; // mock 没有目录对话框
    if (!dir) return null;
    const info = await ipc.invoke("workspace_open", { path: dir });
    applyWorkspace(info);
    setStatus(t("status.wsOpened", { name: info.name }), "ok");
    return info;
  }

  async function refreshWorkspace() {
    if (!state.workspace.root) return null;
    const info = await ipc.invoke("workspace_get");
    applyWorkspace(info);
    return info;
  }

  async function closeWorkspace() {
    const info = await ipc.invoke("workspace_close");
    applyWorkspace(info);
    state.search.hits = [];
    state.search.done = null;
    setStatus(t("status.wsClosed"), "");
  }

  /**
   * 在文件管理器里显示（真机上由 opener 插件完成）。
   *
   * 这里原来调的是 `T.opener.open(...)`，并判 `typeof T.opener.open === "function"`
   * —— 而注入的 `window.__TAURI__.opener` 只有 `openPath` / `openUrl` /
   * `revealItemInDir`，**没有 `open`**，所以判据恒假、函数恒返回 `false`：
   * 「在文件管理器中显示」这两个入口（`dialogs.js` 的历史菜单、`sidebar.js` 的右键菜单）
   * 从来没生效过。而且能力位 `opener:default` 只授 `allow-open-url` +
   * `allow-reveal-item-in-dir` + `allow-default-urls`，**没有 `allow-open-path`**，
   * 改成 `openPath` 也会被拒。
   *
   * `revealItemInDir(path)` 才是既已授权、又正好是想要语义的那个（定位到文件本身，
   * 而不是打开父目录）。审计 2026-11-03 M-41。
   */
  async function revealPath(path) {
    const T = window.__TAURI__;
    const op = T && T.opener;
    if (op && typeof op.revealItemInDir === "function") {
      try {
        await op.revealItemInDir(String(path));
        return true;
      } catch (e) {
        console.warn("[opener] revealItemInDir 失败：", e);
        return false;
      }
    }
    return false;
  }

  /* ------------------------------------------------------------------ 外部改动 */

  function handleFsChanges(list) {
    if (!Array.isArray(list) || !list.length) return;
    let treeDirty = false;
    let touched = false;

    for (const c of list) {
      if (c.kind === "dir" || !c.doc_id) {
        treeDirty = true;
        continue;
      }
      const d = state.doc(c.doc_id);
      if (!d) {
        treeDirty = true;
        continue;
      }
      if (c.conflicts) {
        if (!state.conflicts.some((x) => x.docId === c.doc_id)) {
          state.conflicts.push({ path: c.path, docId: c.doc_id, name: d.name });
        }
        touched = true;
        continue;
      }
      if (c.kind === "removed") {
        setStatus(t("fs.removed", { name: d.name }), "warn");
        treeDirty = true;
        touched = true;
        continue;
      }
      // 干净 → 直接采用磁盘版本（不必打扰用户）
      reloadDoc(c.doc_id);
      touched = true;
    }

    if (treeDirty) refreshWorkspace();
    if (touched) emit("fs:changed");
  }

  /** 外部改动后"用磁盘版本"。 */
  async function reloadDoc(id) {
    try {
      // 先撤掉这一份还没落盘的去抖正文（审计 2026-11-03 M-28）。
      //
      // 不撤的话：外部改动 → 用户点「重新加载」→ 350ms 去抖窗口里那份**旧**的
      // 内存正文随后被 `flushBody` 写回会话，要么盖掉刚从磁盘读进来的新内容，
      // 要么让用户"重新加载之后又变回改了的样子"。撤掉是安全的：用户此刻
      // 明确选择了磁盘版本。
      pendingBody.delete(id);
      const doc = await ipc.invoke("doc_reload", { id });
      // 期间又键入了就别覆盖：重新排一次去抖，让用户这次输入赢
      if (pendingBody.has(id)) {
        setStatus(t("fs.reloaded", { name: doc.name }), "ok");
        emit("session:changed");
        return;
      }
      applyResult(doc);
      if (state.active === id) {
        if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();
        if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();
        refreshDerived(id);
      }
      setStatus(t("fs.reloaded", { name: doc.name }), "ok");
      emit("session:changed");
    } catch (e) {
      setStatus(String((e && e.message) || e), "err");
    }
  }

  /** 冲突处理后收口（两种选择都从列表里摘掉）。 */
  function resolveConflict(docId) {
    state.conflicts = state.conflicts.filter((c) => c.docId !== docId);
    emit("fs:changed");
  }

  /* ------------------------------------------------------------------ 搜索 */

  /** 跑一次搜索：有工作区走 Rust 全库，没有就只搜已打开的文档。 */
  async function runSearch(query, opts) {
    const o = opts || {};
    state.search.query = query;
    if (o.regex != null) state.search.regex = !!o.regex;
    if (o.caseSensitive != null) state.search.caseSensitive = !!o.caseSensitive;
    state.search.hits = [];
    state.search.done = null;

    // 上一次还没跑完的先叫停
    if (state.search.requestId) {
      ipc.invoke("search_cancel", { id: state.search.requestId }).catch(() => {});
      state.search.requestId = null;
    }

    if (!query.trim()) {
      state.search.running = false;
      emit("search:changed");
      return;
    }
    if (!state.workspace.root) {
      searchOpenDocs(query);
      emit("search:changed");
      return;
    }

    const requestId = "s-" + Date.now().toString(36) + Math.random().toString(36).slice(2, 6);
    state.search.requestId = requestId;
    state.search.running = true;
    state.search.scope = "workspace";
    emit("search:changed");
    try {
      await ipc.invoke("search_run", {
        req: {
          request_id: requestId,
          query,
          regex: state.search.regex,
          case_sensitive: state.search.caseSensitive,
          max_results: 500,
        },
      });
    } catch (e) {
      state.search.running = false;
      state.search.done = { request_id: requestId, total: 0, files: 0, truncated: false, error: String((e && e.message) || e) };
      emit("search:changed");
    }
  }

  /** 没有工作区时的退路：只在已打开文档里找（老行为，保留）。 */
  function searchOpenDocs(query) {
    state.search.scope = "open";
    state.search.running = false;
    const hits = [];
    let re = null;
    if (state.search.regex) {
      try {
        re = new RegExp(query, state.search.caseSensitive ? "g" : "gi");
      } catch (e) {
        state.search.done = { total: 0, files: 0, truncated: false, error: String((e && e.message) || e) };
        state.search.hits = [];
        return;
      }
    }
    const needle = state.search.caseSensitive ? query : query.toLowerCase();
    let files = 0;
    for (const d of state.docs) {
      if (!state.isTextDoc(d) && !d.body) continue;
      let n = 0;
      const lines = String(d.body || "").split("\n");
      for (let i = 0; i < lines.length; i += 1) {
        const line = lines[i];
        let col = -1;
        if (re) {
          re.lastIndex = 0;
          const m = re.exec(line);
          if (m) col = m.index;
        } else {
          const idx = (state.search.caseSensitive ? line : line.toLowerCase()).indexOf(needle);
          if (idx >= 0) col = idx;
        }
        if (col < 0) continue;
        n += 1;
        hits.push({
          path: d.path || "",
          name: d.name,
          format: d.format,
          line: i + 1,
          column: col + 1,
          text: line.length > 240 ? line.slice(0, 240) + "…" : line,
          docId: d.id,
        });
        if (hits.length >= 500) break;
      }
      if (n) files += 1;
      if (hits.length >= 500) break;
    }
    state.search.hits = hits;
    state.search.done = { total: hits.length, files, truncated: hits.length >= 500, error: null };
  }

  async function cancelSearch() {
    if (!state.search.requestId) return;
    try {
      await ipc.invoke("search_cancel", { id: state.search.requestId });
    } catch (e) {
      /* 已经结束了 */
    }
    state.search.requestId = null;
    state.search.running = false;
    emit("search:changed");
  }

  /** 点一条搜索结果：已打开就激活并跳行，没打开就先打开。 */
  async function openSearchHit(hit) {
    let id = hit.docId || null;
    if (!id) {
      const found = state.docs.find((d) => hit.path && d.path === hit.path);
      if (found) id = found.id;
    }
    if (!id && hit.path) {
      await openPaths([hit.path]);
      const d = state.docs.find((x) => x.path === hit.path);
      id = d ? d.id : null;
    }
    if (!id) return null;
    await activateDoc(id);
    if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();
    if (DGM.editor && DGM.editor.gotoLine) DGM.editor.gotoLine(hit.line, hit.column);
    if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();
    refreshDerived(id);
    return id;
  }

  /** 单实例 / 文件关联转交后，把会话与界面重新对齐。 */
  async function syncSession() {
    const session = await ipc.invoke("session_get");
    applyResult(session);
    emit("session:changed");
  }

  /* ------------------------------------------------------------------ 工作区里的写操作 */
  //
  // 三条都**只**走 Rust 的 workspace_* 命令，路径在那边经 `resolve_in_root` 挡一次
  // （见 app-core::workspace）。前端不自己拼绝对路径，也就没有"绕过守卫"这条缝。

  async function newWorkspaceFile(dir, name, format) {
    const path = await ipc.invoke("workspace_new_file", { dir, name, format });
    await refreshWorkspace();
    await openPaths([path]);
    if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();
    if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();
    refreshDerived(state.active);
    return path;
  }

  async function renameWorkspaceEntry(path, name) {
    const next = await ipc.invoke("workspace_rename", { path, name });
    await refreshWorkspace();
    // 会话里开着的那个文档要跟着改路径，否则它下次保存会写回旧名字。
    //
    // 只改前端副本不够（审计 2026-11-03 M-24）：`doc_save` 用的是**后端**存的
    // `Doc.path`，于是重命名后 Ctrl+S 会在磁盘上重新创建旧文件名（一次重命名
    // 产出两个文件），而保存返回的 `Doc` 又会经 `applyResult` 把前端 path 改回去
    // —— 重命名等于被静默回滚。必须走一次 `doc_save_as` 把后端路径也搬过去
    // （那条命令本来就负责"换路径 + 迁移会话键"）。
    const open = state.docs.find((d) => d.path === path);
    if (open) {
      try {
        const saved = await ipc.invoke("doc_save_as", { id: open.id, path: next });
        applyResult(saved);
        if (state.active === open.id) refreshDerived(open.id);
      } catch (e) {
        // 同步失败要如实说：否则界面上是新名字、后端还是旧路径，下次保存会
        // 在旧名字上复活一份。宁可把错误摆出来。
        setStatus(String((e && e.message) || e), "err");
        // 已经把文件改名成功了，至少让前端与磁盘一致
        open.path = next;
        open.name = String(next).split("/").pop();
        emit("session:changed");
        return next;
      }
    }
    emit("session:changed");
    return next;
  }

  async function deleteWorkspaceEntry(path) {
    await ipc.invoke("workspace_delete", { path });
    await refreshWorkspace();
    emit("fs:changed");
  }

  /* ------------------------------------------------------------------ 云网关 */

  /** 进行中的那一次云状态检查。并发调用**共用同一个 promise** ——
   *  启动时那一查还没回来之前用户完全可能已经点了「账户」，再发一次不只是浪费：
   *  401 时还会多一次令牌轮换，而轮换是**轮换+家族吊销**制的（并发刷新有把用户
   *  所有设备踢下线的风险，见 src-tauri/src/cloud.rs::refresh_tokens）。 */
  let cloudCheck = null;

  /** 拉云端状态（登录与否 + 账户快照）。掉线/未配置都如实落地，不伪造。
   *
   *  结束时一定把 `cloud.checked` 置真（失败也算查过一轮，但留 `lastError`），
   *  这样界面能区分"还没查"与"查完是未登录"。 */
  async function cloudRefresh() {
    if (cloudCheck) return cloudCheck;
    cloudCheck = (async () => {
      state.cloud.loading = true;
      emit("cloud:changed");
      try {
        state.cloud.status = (await ipc.invoke("cloud_status")) || { signed_in: false, base_url: "", account: null };
        state.cloud.lastError = "";
      } catch (e) {
        state.cloud.lastError = String((e && e.message) || e);
        state.cloud.status = { signed_in: false, base_url: "", account: null };
      }
      state.cloud.checked = true;
      state.cloud.loading = false;
      emit("cloud:changed");
      if (state.cloud.status.signed_in) {
        await Promise.all([cloudDocs(), cloudFolders()]);
      }
      // 恢复已有会话时也把模型别名取回来 —— 否则重开应用后 AI 面板会说"没有模型"，
      // 直到用户重新登录一次（那正是这次要修的观感问题）。
      // 但这种场合**只补"空/悬空"的默认**，不覆盖用户上次挑的模型（见 autoPickGatewayModel）。
      await refreshGatewayModels("ifMissing");
      return state.cloud.status;
    })();
    try {
      return await cloudCheck;
    } finally {
      cloudCheck = null;
    }
  }

  async function cloudLogin(email, password) {
    const account = await ipc.invoke("cloud_login", { email, password });
    state.cloud.status = { signed_in: true, base_url: (state.settings.cloud || {}).base_url || "", account };
    state.cloud.checked = true; // 登录是"确知"的一条路，别再让界面停在"正在检查"
    emit("cloud:changed");
    await Promise.all([cloudDocs(), cloudFolders()]);
    // 登录这个动作明确要求：落到第一个网关模型为默认（用户拍板）。
    await refreshGatewayModels("always");
    return account;
  }

  async function cloudLogout() {
    await ipc.invoke("cloud_logout");
    state.cloud.status = { signed_in: false, base_url: (state.settings.cloud || {}).base_url || "", account: null };
    state.cloud.checked = true; // 登出是确定状态
    state.cloud.docs = null;
    state.cloud.folders = null;
    state.aiGateway.models = [];
    state.aiGateway.lastError = "";
    // 默认模型若指着网关别名，登出后它就不存在了：留着会让状态栏一直显示一个
    // 用户再也选不到的名字，所以清掉，交给 currentModel() 回落到可用的本地模型。
    if (state.isGatewayModel(state.ai().default_model)) {
      await patchSettings({ ai: { default_model: "" } });
    }
    emit("cloud:changed");
  }

  /** Rust 侧判定"会话死了"（令牌续期被服务端拒绝）时会广播 `cloud://changed`。
   *  这里立刻重查云状态，并做与登出一致的收尾（清掉指向网关的默认别名）——
   *  否则就是用户看到的怪象：侧栏还登录着，AI 一调就报 token 过期（2026-10-16）。 */
  ipc.on("cloud://changed", async () => {
    try {
      await cloudRefresh();
      if (!state.cloud.status.signed_in && state.isGatewayModel(state.ai().default_model)) {
        await patchSettings({ ai: { default_model: "" } });
      }
    } catch (e) {
      console.error("[DGM] cloud session refresh failed:", e);
    }
  });

  /** 拉云网关**可用模型别名**（`GET /v1/ai/models`）。
   *
   *  失败时**清空列表而不是留着旧的**：这份数据是"当前账号能用什么"，
   *  留旧的等于让用户对着一个已经被服务端拿掉的别名点半天。
   *  空列表是正常结果（无 AI 权益时服务端就是 `data: []` + 200），不是错误。
   *
   *  `autoPick` 见 `autoPickGatewayModel`：登录用 `"always"`，启动/回连用 `"ifMissing"`。
   */
  async function refreshGatewayModels(autoPick) {
    if (!state.cloud.status.signed_in) {
      state.aiGateway.models = [];
      state.aiGateway.lastError = "";
      emit("cloud:changed");
      return [];
    }
    state.aiGateway.loading = true;
    emit("cloud:changed");
    try {
      const res = await ipc.invoke("ai_gateway_models");
      state.aiGateway.models = (res && res.items) || [];
      state.aiGateway.lastError = "";
    } catch (e) {
      state.aiGateway.models = [];
      state.aiGateway.lastError = String((e && e.message) || e);
    }
    state.aiGateway.loading = false;
    emit("cloud:changed");
    await autoPickGatewayModel(autoPick);
    return state.aiGateway.models;
  }

  /** 把默认模型落到**第一个网关模型**上 —— 否则刚登录的用户打开 AI 面板仍然看到
   *  "还没有设置 AI 模型"，还得自己点一次才算能用。
   *
   *  `mode="always"`：登录这个动作要求如此（用户拍板）。
   *  `mode="ifMissing"`：只在默认**空或悬空**（指向已不存在的模型）时补一个。
   *    启动/回连属于这一类 —— 每次开应用都把用户上次挑的模型拽回第一个，是更烦人的 bug。
   *
   *  列表为空（没权益 / 拉取失败）就什么都不做，绝不硬塞一个不能用的 id。 */
  async function autoPickGatewayModel(mode) {
    const gw = state.gatewayModels();
    if (!gw.length) return;
    const first = GW_PREFIX + gw[0].id;
    const cur = state.ai().default_model || "";
    if (cur === first) return;
    if (mode !== "always") {
      const live = state.modelChoices().some((m) => m.id === cur);
      if (cur && live) return;
    }
    await patchSettings({ ai: { default_model: first } });
  }

  async function cloudDocs() {
    if (!state.cloud.status.signed_in) return null;
    state.cloud.loading = true;
    emit("cloud:changed");
    try {
      state.cloud.docs = await ipc.invoke("cloud_docs_list");
      state.cloud.lastError = "";
    } catch (e) {
      state.cloud.lastError = String((e && e.message) || e);
    }
    state.cloud.loading = false;
    emit("cloud:changed");
    return state.cloud.docs;
  }

  /** 云目录全集（建树用）。与 cloudDocs 一起构成"云端文档"视图的两个数据面。 */
  async function cloudFolders() {
    if (!state.cloud.status.signed_in) return null;
    state.cloud.loading = true;
    emit("cloud:changed");
    try {
      state.cloud.folders = await ipc.invoke("cloud_folders");
      state.cloud.lastError = "";
    } catch (e) {
      state.cloud.lastError = String((e && e.message) || e);
    }
    state.cloud.loading = false;
    emit("cloud:changed");
    return state.cloud.folders;
  }

  /** 新建目录（可为空）。成功后重新拉目录全集与文档列表 —— 树要跟着长。 */
  async function cloudFolderCreate(path) {
    const created = await ipc.invoke("cloud_folder_create", { path });
    await Promise.all([cloudFolders(), cloudDocs()]);
    return created;
  }

  /** 把当前文档存到云端。
   *
   *  乐观锁三件套都在文档上记着：`cloudId`（服务端认的 id）、
   *  `cloudVersion`（上次存/取的版本号）。新建传 version=0（If-Match: 0 = 仅当不存在时创建）；
   *  更新必须带版本号 —— 服务端 If-Match 省略 = 仅当不存在时创建，会直接 409（联调实测）。
   *  存成功后把新版本号记回去，下次保存才是"更新"。
   *
   *  `path` / `name` 由「保存到云端」窗口给（不传 = 用文档自己的名字、落到根目录）——
   *  保存与改名一次请求搞定（服务端 PUT 的 name/path 就是入口），不必再多一次 PATCH。
   */
  async function cloudSaveActive(path, name, force) {
    const d = state.activeDoc();
    if (!d) return null;
    const saved = await ipc.invoke("cloud_doc_save", {
      id: d.cloudId || "",
      version: d.cloudVersion || 0,
      name: name || d.name,
      // 不传 path = 沿用打开时的云端目录（否则会把文档挪到根）
      path: path == null ? d.cloudPath || "" : path,
      format: d.format,
      body: d.body,
      force: !!force,
    });
    // 云端名字跟着「保存到云端」窗口里填的走。只有无本地路径的文档以云端名字为准：
    // File 文档的显示名由路径决定，云端名不该改它的标签页。
    const cloudName = d.path ? "" : saved.name || name || d.name;
    // 记在旁路表里（审计 2026-11-03 M-25）：挂在 doc 对象上会被 `applyResult` 抹掉
    rememberCloudIdentity(d.id, saved.id, saved.version, saved.path || d.cloudPath || "", cloudName);
    // 保存成功后：清掉这次的去抖落盘，把正文同步给后端，再清脏标（否则 flush 会把 dirty 点亮）
    pendingBody.delete(d.id);
    try { await ipc.invoke("doc_set_body", { id: d.id, body: d.body }); } catch (_) {}
    // 无本地路径的文档：落成 Cloud 身份（不再算草稿/不再写本地草稿仓）。
    // 有本地路径的文件保持 File：云端保存不该清掉本地未保存标记。
    if (!d.path) {
      try {
        // 名字一起交给后端（理由见 cloudOpenDoc）：只改前端对象的话，
        // 下一次 Session 形响应会把它盖回「未命名-N.ext」
        const marked = await ipc.invoke("doc_mark_cloud", { id: d.id, name: cloudName });
        if (marked) upsertDoc(marked);
      } catch (_) {}
    }
    if (ipc.isWeb) { try { await ipc.invoke("doc_mark_saved", { id: d.id }); } catch (_) {} }
    d.dirty = false;
    if (cloudName) d.name = cloudName;
    else if (name) d.name = name;
    emit("session:changed");
    await Promise.all([cloudDocs(), cloudFolders()]);
    return saved;
  }

  async function cloudOpenDoc(id, path) {
    // 同一份云端文档已经开着：只把那个标签页切到前面，**不再开第二个**。
    // 也**不重新拉正文**：本地可能有未保存改动，点侧栏的语义是"带我去那个标签页"，
    // 不是"用云端版本覆盖我"。身份认 `cloudId`（Doc 结构本身没有这个字段，
    // 由 `cloudIdentity` 旁路表在 `applyResult` 时补回）。
    const already = state.docs.find((d) => (cloudIdentity.get(d.id) || d).cloudId === id);
    if (already) {
      const ident = cloudIdentity.get(already.id) || {};
      refreshRecentCloud(
        id,
        already.name || ident.name,
        already.format,
        path || ident.path || already.cloudPath || "",
      );
      if (state.active !== already.id) {
        await activateDoc(already.id);
        if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();
        if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();
        await refreshDerived(already.id);
      }
      return already;
    }
    const body = await ipc.invoke("cloud_doc_open", { id });
    // 云文档没有磁盘路径：开成一个"无路径"的文档，cloudId 记着，保存时回写云端
    let doc = await ipc.invoke("doc_new", { format: body.format });
    if (doc) {
      const name = body.name || doc.name;
      doc.name = name;
      doc.body = body.body;
      await ipc.invoke("doc_set_body", { id: doc.id, body: body.body });
      // 显式落成 Cloud：它不是本地草稿，草稿恢复/退出 flush 都不该碰它。
      // 名字必须**一起交给后端**：`doc_new` 给的是「未命名-N.ext」，而任何 Session 形响应
      // （`doc_activate` / `doc_close` / `session_get`）都会整组替换 `state.docs` ——
      // 名字只写在前端对象上，切一次标签页就变回「未命名」（2026-11-14 报的问题）。
      try {
        const marked = await ipc.invoke("doc_mark_cloud", { id: doc.id, name });
        // 名字以**服务端给的那份**为准：后端实现未必认得新增的 `name` 参数
        // （网页版后端 / 旧桌面版），返回的 Doc 里可能还是「未命名-N.ext」。
        if (marked && marked.id) doc = { ...marked, name };
      } catch (_) {
        /* mark 失败也要留住名字：下面 upsertDoc 用的是本地对象 */
      }
      upsertDoc(doc);
      // 乐观锁起点（审计 2026-11-03 M-25）：必须进旁路表，否则下一次
      // Session 形响应就把版本号抹了，再保存会在云端多出一份文档。
      rememberCloudIdentity(doc.id, body.id, body.version, body.path || path || "", name);
      doc.cloudPath = body.path || path || "";
      doc.dirty = false;
      state.active = doc.id;
      refreshRecentCloud(body.id || id, name, body.format, doc.cloudPath);
      emit("session:changed");
      if (DGM.editor && DGM.editor.loadActive) DGM.editor.loadActive();
      if (DGM.preview && DGM.preview.schedule) DGM.preview.schedule();
      await refreshDerived(doc.id);
    }
    return doc;
  }

  async function cloudDeleteDoc(id) {
    await ipc.invoke("cloud_doc_delete", { id });
    await cloudDocs();
  }

  /* ------------------------------------------------------------------ 设置 */

  function applyThemeAttrs() {
    const s = state.settings;
    if (!s) return;
    const html = document.documentElement;
    // 主题：auto 落到系统偏好（只在应用层解析，settings.theme 仍保存 auto）
    let theme = s.theme || "light";
    if (theme === "auto") {
      theme = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
    }
    html.dataset.theme = theme === "dark" ? "dark" : "light";
    html.dataset.density = s.density || "normal";
    html.dataset.accent = s.accent || "pine";
  }

  async function patchSettings(patch) {
    // 本地先合并（让界面即时响应），再落盘并采用 Rust 返回的全量对象
    state.settings = await ipc.invoke("settings_patch", { patch });
    applyThemeAttrs();
    emit("settings:changed");
    return state.settings;
  }

  /* ------------------------------------------------------------------ 会话 / 文档 */

  /** 把一份文档并进会话。
   *
   *  **要求 `id`，且**就地合并**（不换对象）：
   *   - 没有 `id` 的一律忽略 —— 真机上出过两类"塞垃圾进 state.docs"的事故：
   *     `doc_set_layout` 曾返回 `bool`，`upsertDoc(true)` 把 `true` 塞进去；
   *     `doc_set_view_mode` 返回的是 Session（`{docs, active}`）也照塞。两者现在都返回 Doc
   *     （见 Rust 侧注释），这道守卫是防止下一次再漂。
   *   - 就地合并是因为**别的模块抓着这些对象用**（渲染、对话框、自检的局部变量）：
   *     整对象替换会把它们的引用变成"过去的快照"，界面看着像没生效。
   */
  function upsertDoc(doc) {
    if (!doc || !doc.id) return;
    const i = state.docs.findIndex((d) => d.id === doc.id);
    if (i >= 0) Object.assign(state.docs[i], doc);
    else state.docs.push(doc);
  }

  /** 同时接受 Session 与 Doc（契约未固定返回值时的兜底）。 */
  function applyResult(res) {
    if (!res) return;
    if (res.docs) {
      state.docs = res.docs;
      state.active = res.active != null ? res.active : state.active;
      if (!state.active && state.docs.length) state.active = state.docs[0].id;
    } else if (res.id) {
      upsertDoc(res);
    }
    // 云身份不在后端 `Doc` 上，而这里整组替换了 `state.docs` —— 挂在前端 doc 对象上的
    // `cloudId` / `cloudVersion` 会因此蒸发（审计 2026-11-03 M-25）。之后「保存到云端」
    // 会发 `id:"" version:0`（= 仅当不存在时创建）⇒ 409 冲突，或改名后在云端多出一份。
    // 所以身份放在旁路 Map 里，`applyResult` 碰不到它。
    if (res.docs) {
      // 顺手清掉已关闭文档的身份，免得 Map 只增不减
      const live = new Set(res.docs.map((d) => d.id));
      for (const k of Array.from(cloudIdentity.keys())) {
        if (!live.has(k)) cloudIdentity.delete(k);
      }
    }
    for (const d of state.docs) {
      const c = cloudIdentity.get(d.id);
      if (c) {
        d.cloudId = c.cloudId;
        d.cloudVersion = c.cloudVersion;
        d.cloudPath = c.path;
        // 名字也补回来：云端文档的名字来自服务端，不以「未命名-N.ext」为准
        if (c.name) d.name = c.name;
      }
    }
  }

  /** 云文档身份旁路表：`docId -> { cloudId, cloudVersion, path, name }`。
   *
   *  为什么不挂在 doc 对象上：后端 `Doc` 没有 cloudId/cloudVersion，任何 Session 形响应
   *  （`doc_open_paths` / `doc_close` / `doc_activate`）都会整组替换 `state.docs`。
   *  乐观锁靠这两个值，丢了就会重复创建云端文档。
   *  `name` 也在表里：后端实现（桌面 Rust / 网页版后端）未必把云端名字写进 Doc，
   *  名字一丢标签页就显示「未命名-N.ext」。 */
  const cloudIdentity = new Map();

  /** 记下一份文档的云身份（同时写一份到 doc 对象上，方便读）。 */
  function rememberCloudIdentity(docId, cloudId, cloudVersion, cloudPath, cloudName) {
    if (!docId) return;
    if (!cloudId && !cloudVersion) {
      cloudIdentity.delete(docId);
    } else {
      cloudIdentity.set(docId, {
        cloudId: cloudId || "",
        cloudVersion: cloudVersion || 0,
        path: cloudPath || "",
        name: cloudName || "",
      });
    }
    const d = state.docs.find((x) => x.id === docId);
    if (d) {
      d.cloudId = cloudId || "";
      d.cloudVersion = cloudVersion || 0;
      d.cloudPath = cloudPath || "";
      if (cloudName) d.name = cloudName;
    }
  }

  /** 「最近打开」在**网页版**最多留多少条：桌面版由 Rust 侧保存完整历史
   *  （「文件打开历史」窗口要全量），网页版每次打开都会写服务端设置，必须有上限。 */
  const RECENT_MAX = 20;

  /** 网页版的文件路径是**会话级句柄令牌**（`webfile:…`），同一个文件重开一次就换一个；
   *  桌面版是稳定的磁盘路径。去重键只能按平台分开，否则网页版会堆出一串同名条目。 */
  function isWebHandle(path) {
    return !!(ipc.isWeb && /^(webfile|webdir|download):/.test(String(path || "")));
  }

  /** 把整份 recent 写回设置（服务端 / settings.json）。
   *
   *  网页版每次都用；桌面版的**新增**由 Rust 在打开命令里落盘，这里只负责
   *  没有 Rust 入口的**删除**（例如云端文档已被删掉、点开失败后移出列表）。 */
  function persistRecent(list) {
    try {
      patchSettings({ recent: list.map((r) => ({ ...r })) }).catch(() => {});
    } catch (_) {
      /* 设置还没就绪：下次打开会再写 */
    }
  }

  function refreshRecent(doc) {
    if (!doc || !state.settings || !doc.path) return;
    const list = state.settings.recent || [];
    const same = isWebHandle(doc.path)
      ? (r) => r.name === doc.name && r.format === doc.format
      : (r) => r.path === doc.path;
    const i = list.findIndex(same);
    if (i >= 0) list.splice(i, 1);
    list.unshift({ path: doc.path, name: doc.name, format: doc.format, opened_at: Date.now() });
    if (ipc.isWeb && list.length > RECENT_MAX) list.length = RECENT_MAX;
    if (ipc.isWeb) persistRecent(list);
  }

  /** 云端文档的「最近打开」：没有磁盘路径，去重键是 `cloud_id`。
   *
   *  桌面版的完整历史由 Rust 的 `cloud_doc_open` 落盘（`remember_recent_cloud`）；
   *  这里同步内存里的 settings.recent，让欢迎页/菜单/侧栏立即看到。
   *  网页版则照旧把整份列表写回服务端设置。 */
  function refreshRecentCloud(cloudId, name, format, cloudPath) {
    if (!cloudId || !state.settings) return;
    if (!Array.isArray(state.settings.recent)) state.settings.recent = [];
    const list = state.settings.recent;
    const i = list.findIndex((r) => r.cloud_id === cloudId);
    if (i >= 0) list.splice(i, 1);
    list.unshift({
      path: "",
      name: name || "",
      format: format || "",
      opened_at: Date.now(),
      cloud_id: cloudId,
      cloud_path: cloudPath || "",
    });
    if (ipc.isWeb && list.length > RECENT_MAX) list.length = RECENT_MAX;
    if (ipc.isWeb) persistRecent(list);
    emit("settings:changed");
  }

  /** 删掉一条「最近打开」：句柄失效的行点一次失败后就该消失，不该一直躺在列表里。
   *  云端条目没有 path，必须按 `cloudId` 找；删除也要落盘（否则重启后从
   *  Rust 保存的历史里回来）。 */
  function dropRecent(path, cloudId) {
    if ((!path && !cloudId) || !state.settings) return;
    const list = state.settings.recent || [];
    const i = list.findIndex((r) => (cloudId ? r.cloud_id === cloudId : r.path === path));
    if (i < 0) return;
    list.splice(i, 1);
    if (ipc.isWeb || cloudId) persistRecent(list);
    emit("settings:changed");
  }

  async function newDoc(format) {
    const doc = await ipc.invoke("doc_new", { format });
    applyResult(doc);
    state.active = doc && doc.id ? doc.id : state.active;
    emit("session:changed");
    // 「设置 → 默认配色」只作用于**新建文档**：选一次就把块写进新正文，
    // 之后再打开任何文件都不会凭空上色（打开文件不变脏）。
    const def = (state.settings && state.settings.diagram_palette) || "";
    const made = doc && doc.id ? state.doc(doc.id) || doc : null;
    // PlantUML 第一版不参与配色（Rust 侧 no-op、预览不提供配色入口）：
    // 不能给它记上一个永远没有颜色块的 scheme，否则像"配色失效"。
    if (def && made && state.isTextDoc(made) && made.format !== "plantuml" && DGM.preview && DGM.preview.applyScheme) {
      try {
        await DGM.preview.applyScheme(made, def, "only_uncolored");
      } catch (e) {
        /* 展开失败（如引擎缺失）不该挡住新建 */
      }
    }
    return doc;
  }

  async function openPaths(paths) {
    const res = await ipc.invoke("doc_open_paths", { paths });
    applyResult(res);
    emit("session:changed");
    // 打开之后探测配色：已经烘焙过就照文件里的，否则按图的内容挑一个（**不写正文**）
    await detectPalette(res, paths);
    return res;
  }

  /** 打开文件时的配色探测（Rust 侧的纯函数：不发请求、不写盘）。
   *
   *  只在"这份文件没有记过色系"时做；探测结果只落 `doc.scheme`（渲染期生效 + 按文件记住），
   *  **不碰正文** —— 所以打开文件不会变脏，关掉也不会问你保存。
   */
  async function detectPalette(res, paths) {
    const want = new Set((paths || []).map((p) => String(p).replace(/\\/g, "/").toLowerCase()));
    const docs = (res && res.docs) || state.docs;
    for (const d of docs) {
      if (!d || !d.path || !state.isTextDoc(d)) continue;
      if (!want.has(String(d.path).replace(/\\/g, "/").toLowerCase())) continue;
      if (d.scheme !== undefined && d.scheme !== null) continue; // 记过的选择优先
      let probe = null;
      try {
        probe = await ipc.invoke("palette_probe", { req: { body: d.body || "", format: d.format } });
      } catch (e) {
        continue; // 探测失败不该挡住打开
      }
      // ① 文件里自带我们的块 ⇒ 采纳它（文件即真源；换台机器/换工具也一致）
      if (probe && probe.baked) {
        try {
          await setScheme(d.id, probe.baked);
        } catch (e) {
          /* 色系已下线之类：忽略 */
        }
        continue;
      }
      // ② 只按内容**推测**：不落 scheme、不写正文 —— 打开文件不该变脏。
      //    （以前这里会静默把推测结果存成这份文档的色系，等于打开就上色。）
      if (probe && probe.suggested) {
        d.suggested = probe.suggested;
        if (DGM.status) {
          const why = probe.why ? DGM.i18n.t("preview.palette.why." + probe.why) : "";
          const name = (state.palette(probe.suggested) || {}).name_zh && DGM.i18n.lang === "en-US"
            ? state.palette(probe.suggested).name_en
            : (state.palette(probe.suggested) || {}).name_zh || probe.suggested;
          DGM.status(DGM.i18n.t("preview.palette.detected", { name, why }), "");
        }
      }
    }
  }

  async function saveDoc(id, as, path) {
    const payload = { id };
    if (as) payload.path = path || null;
    // mock / 未提供 path 时：让上层先弹保存对话框拿路径
    const doc = await ipc.invoke(as ? "doc_save_as" : "doc_save", payload);
    applyResult(doc);
    if (doc) refreshRecent(doc);
    emit("session:changed");
    return doc;
  }

  async function closeDoc(id) {
    // 画布型：连同它的承载实例一起销毁，否则常驻 iframe 会一直留着已关文档的内容
    const closing = state.doc(id);
    const res = await ipc.invoke("doc_close", { id });
    if (closing && state.isCanvasDoc(closing) && DGM.canvas && DGM.canvas.supports(closing.format)) {
      const stillOpen = ((res && res.docs) || state.docs).some((d) => d.format === closing.format);
      if (!stillOpen) DGM.canvas.teardown(closing.format);
    }
    applyResult(res);
    delete state.issuesByDoc[id];
    delete state.outlineByDoc[id];
    delete state.scopeByDoc[id];
    emit("session:changed");
    return res;
  }

  async function activateDoc(id) {
    if (state.active === id) return;
    const res = await ipc.invoke("doc_activate", { id });
    applyResult(res);
    state.active = id;
    emit("session:changed");
  }

  /** 编辑器改动：本地即时更新（脏标/预览/大纲立刻反映），落盘去抖。
   *
   *  撤销/重做由 CodeMirror 自己的历史维护，和这里的落盘调度无关：自动保存关闭时
   *  正文只在内存里变，Ctrl+Z / Ctrl+Y 照样可用。
   */
  let bodyTimer = 0;
  const pendingBody = new Map();
  function setBody(id, body) {
    const d = state.doc(id);
    if (!d) return;
    if (d.body === body) return;
    d.body = body;
    d.dirty = true;
    emit("doc:changed");
    pendingBody.set(id, body);
    clearTimeout(bodyTimer);
    bodyTimer = setTimeout(flushBody, (state.settings && state.settings.editor.debounce_ms) || 350);
  }
  async function flushBody() {
    const entries = Array.from(pendingBody.entries());
    pendingBody.clear();
    const touched = [];
    for (const [id, body] of entries) {
      try {
        const doc = await ipc.invoke("doc_set_body", { id, body });
        if (doc) upsertDoc(doc);
        touched.push(id);
      } catch (e) {
        console.warn("[DGM] doc_set_body 失败：", e && e.message);
      }
    }
    emit("session:changed");
    // 逐份刷新派生数据（审计 2026-11-03 L-22）。
    //
    // 原来只刷 `state.active`：编辑文档 A 后在 350ms 去抖窗口内切到标签 B，
    // flush 落的是 A 的正文、刷的却是 B 的 issues/outline/scope ——
    // A 的问题面板与状态栏（issueTotals 汇总**所有**文档）就停在旧值。
    for (const id of touched) {
      await refreshDerived(id);
    }
  }

  /** 整块替换正文：立即同步到后端缓冲区，不等 350ms 去抖（**不等于落盘**）。
   *
   *  `opts.hold = true` ⇒ 这次改动不参与自动保存，并撤掉已排定的那次：
   *  "程序生成、先看效果"的正文（AI 结果、格式转换产物、打开文件补配色）用它 ——
   *  用户按 Ctrl+S 才写盘。
   */
  async function setBodyNow(id, body, opts) {
    const d = state.doc(id);
    if (!d) return;
    d.body = body;
    d.dirty = true;
    emit("doc:changed");
    const doc = await ipc.invoke("doc_set_body", { id, body, hold: !!(opts && opts.hold) });
    if (doc) upsertDoc(doc);
    emit("session:changed");
    await refreshDerived(id);
  }

  let caretTimer = 0;
  function setCaret(id, line, col) {
    const d = state.doc(id);
    if (!d) return;
    d.caret_line = line;
    d.caret_col = col;
    emit("doc:changed");
    clearTimeout(caretTimer);
    caretTimer = setTimeout(() => {
      ipc.invoke("doc_set_caret", { id, line, col }).catch(() => {});
      refreshScope(id);
    }, 160);
  }

  async function setViewMode(id, mode) {
    const d = state.doc(id);
    if (!d || state.isCanvasDoc(d)) return;
    d.view_mode = mode;
    emit("doc:changed");
    try {
      const doc = await ipc.invoke("doc_set_view_mode", { id, mode });
      if (doc) upsertDoc(doc);
    } catch (e) {
      /* 视图模式落盘失败不阻断交互 */
    }
    // 关闭「记住每个标签页视图模式」时，所有文本型标签页跟随
    if (state.settings && state.settings.editor && !state.settings.editor.per_doc_view) {
      for (const other of state.docs) {
        if (other.id !== id && state.isTextDoc(other)) other.view_mode = mode;
      }
    }
    emit("session:changed");
  }

  /** 布局引擎（按文档）。合法值来自注册表（DOT 六种 / D2 三种 / Mermaid 两种）。
   *
   *  后端在 `render-opts.json` 里**按文件路径记住**这次选择，下次打开这个文件就恢复它；
   *  未保存的标签页没有路径，记不了（保存那一刻按新路径记上，见 `doc_save` 那条路）。
   *
   *  `doc_set_layout` 返回**文档**（契约：单文档变更 → Doc），所以 `upsertDoc` 收的是对象；
   *  早先它返回 bool，`if (doc) upsertDoc(doc)` 会把 `true` 当成文档塞进 `state.docs`
   *  （真机上多出一个空标签页；mock 后端返回的是 Doc，所以探针看不见这个 bug）。
   */
  async function setLayout(id, layout) {
    const d = state.doc(id);
    if (!d) return;
    const prev = d.layout;
    d.layout = layout;
    emit("doc:changed");
    try {
      const doc = await ipc.invoke("doc_set_layout", { id, layout });
      if (doc && doc.id) upsertDoc(doc);
    } catch (e) {
      // 后端不认这个值（注册表里没有 / 文档不在了）：把界面改回去 ——
      // 让控件显示一个没生效的选择，比看得见地回弹更糟。
      d.layout = prev;
      emit("doc:changed");
    }
  }

  /** Mermaid 外观模式（classic / neo / handDrawn / auto），按文档落盘且按文件记住 —— 与 setLayout 同一套约定。 */
  async function setLook(id, look) {
    const d = state.doc(id);
    if (!d) return;
    const prev = d.look;
    d.look = look;
    emit("doc:changed");
    try {
      const doc = await ipc.invoke("doc_set_look", { id, look });
      if (doc && doc.id) upsertDoc(doc);
    } catch (e) {
      d.look = prev;
      emit("doc:changed");
    }
  }

  /** 文档级图表字号：`null` = 跟随设置，`0` = 不干预，`1..=48` = 统一 px。
   *
   *  与 setLayout 同一套：先乐观改本地（弹层立即回显），后端拒绝就回滚；
   *  Rust 侧按文件路径记进 `render-opts.json`，未保存的标签页没有路径、记不了。
   */
  async function setFontSize(id, size) {
    const d = state.doc(id);
    if (!d) return;
    const prev = d.font_size;
    d.font_size = size;
    emit("doc:changed");
    try {
      const doc = await ipc.invoke("doc_set_font_size", { id, size });
      if (doc && doc.id) upsertDoc(doc);
    } catch (e) {
      d.font_size = prev;
      emit("doc:changed");
    }
  }

  /* ------------------------------------------------------------------ 自动配色 */

  /** 色系表里的一项（`null` = 这个 id 不认识，比如旧配置里的珊瑚）。 */
  function palette(id) {
    if (!id) return null;
    return (state.palettes || []).find((p) => p.id === id) || null;
  }

  /** 这份文档**实际生效**的色系 id：文档级 > 全局默认；`""` = 不上自动色。
   *
   *  三条状态各有含义，别混：`doc.scheme == null` = 跟随默认（后端字段缺省也是 null），
   *  `doc.scheme === ""` = 这份明确不要，`doc.scheme === "pine"` = 这份指定。
   */
  /** 这份文档生效的色系：**只认文档自己的选择**。
   *
   *  以前 `null` 会回落到「设置 → 默认配色」，但配色现在是**正文内容**（选一次就写进文件），
   *  回落会让"没选过的文档"在渲染期凭空上色 —— 那正是我们要去掉的隐藏状态。
   *  默认配色改为只作用于**新建文档**（见 `newDoc`）。
   */
  function schemeOf(doc) {
    const d = doc || state.activeDoc();
    if (d && d.scheme !== undefined && d.scheme !== null) return d.scheme;
    return "";
  }

  /** 设文档级色系：`null` = 跟随默认，`""` = 关闭，其余必须是注册表里的 id。 */
  async function setScheme(id, scheme) {
    const d = state.doc(id);
    if (!d) return;
    const prev = d.scheme;
    d.scheme = scheme;
    emit("doc:changed");
    try {
      const doc = await ipc.invoke("doc_set_scheme", { id, scheme });
      if (doc && doc.id) upsertDoc(doc);
    } catch (e) {
      d.scheme = prev;
      emit("doc:changed");
      throw e;
    }
  }

  /** 按色系把一份正文重排（确定性展开，Rust 侧实现）。色系为空 / 画布型 ⇒ 原样返回。
   *
   *  返回 `{body, changed, applied, skipped, styles_removed}`；**调用方决定写不写回**。
   *  失败**不吞**：抛出去，由调用方如实报（配色失败不该伪装成"已完成"）。
   */
  async function paint(body, format, scheme, mode) {
    if (!scheme) return { body, changed: false, applied: 0, skipped: 0, styles_removed: 0 };
    const res = await ipc.invoke("palette_apply", {
      req: {
        body,
        format,
        palette: scheme,
        dark: document.documentElement.dataset.theme === "dark",
        // 连线开关是**全局偏好**（设置 → 外观），缺省视为开
        edges: !(state.settings && state.settings.palette_edges === false),
        mode: mode || "only_uncolored",
      },
    });
    return res || { body, changed: false, applied: 0, skipped: 0, styles_removed: 0 };
  }

  /** 体检：我们那块之外还剩多少处颜色痕迹 + 结构签名。 */
  async function scanPalette(body, format) {
    return ipc.invoke("palette_scan", { req: { body, format } });
  }

  /** 清除配色：只删程序生成的那一段（手写样式不动）。 */
  async function clearPalette(body, format) {
    const res = await ipc.invoke("palette_clear", { req: { body, format } });
    return res || { body, changed: false, applied: 0, skipped: 0, styles_removed: 0 };
  }

  /* ------------------------------------------------------------------ 派生数据 */

  async function refreshDerived(id) {
    if (!id || !state.doc(id)) return;
    await Promise.all([refreshIssues(id), refreshOutline(id), refreshScope(id)]);
  }

  async function refreshIssues(id) {
    try {
      state.issuesByDoc[id] = (await ipc.invoke("doc_issues", { id })) || [];
    } catch (e) {
      state.issuesByDoc[id] = [];
    }
    // C3-2：前端引擎校验（真实行列/语义）并入问题面板。
    // 同一行冲突时**引擎优先**：真解析带真实列，比行扫描的粗略判断准；
    // 其它行保留 Rust 的结论（旧扫描器能报的问题因此不回归）。
    // 引擎不可用 / 超大文档返回 []，此时面板完全等于原来的 Rust 结果，不假红。
    try {
      const d = state.doc(id);
      if (d && DGM.engineLint) {
        const eng = (await DGM.engineLint.issues(d)) || [];
        if (eng.length) {
          const byLine = new Map((state.issuesByDoc[id] || []).map((i) => [i.line, i]));
          for (const e of eng) if (e && e.line) byLine.set(e.line, e);
          state.issuesByDoc[id] = [...byLine.values()].sort((a, b) => (a.line || 0) - (b.line || 0));
        }
      }
    } catch (e) {
      /* 引擎校验失败不阻塞问题面板 */
    }
    emit("issues:changed");
  }

  async function refreshOutline(id) {
    try {
      state.outlineByDoc[id] = (await ipc.invoke("doc_outline", { id })) || [];
    } catch (e) {
      state.outlineByDoc[id] = [];
    }
    emit("outline:changed");
  }

  async function refreshScope(id) {
    try {
      state.scopeByDoc[id] = (await ipc.invoke("doc_scope", { id })) || "";
    } catch (e) {
      state.scopeByDoc[id] = "";
    }
    emit("scope:changed");
  }

  /** 打开的文档的问题总数（状态栏 / 面板 tab 角标用）。 */
  function issueTotals() {
    let err = 0;
    let warn = 0;
    for (const d of state.docs) {
      for (const i of state.issuesByDoc[d.id] || []) {
        if (i.severity === "error") err += 1;
        else warn += 1;
      }
    }
    return { err, warn, all: err + warn };
  }

  /* ------------------------------------------------------------------ 日志 / 用量 */

  function stamp() {
    const n = new Date();
    return [n.getHours(), n.getMinutes(), n.getSeconds()].map((x) => String(x).padStart(2, "0")).join(":");
  }

  function pushOutput(message, kind) {
    state.logs.output.push({ t: stamp(), message, kind: kind || "" });
    if (state.logs.output.length > 500) state.logs.output.shift();
    emit("logs:changed");
  }

  function pushConvert(entry) {
    state.logs.convert.unshift(
      Object.assign({ t: stamp(), ok: true }, entry),
    );
    if (state.logs.convert.length > 100) state.logs.convert.pop();
    emit("logs:changed");
  }

  function addUsage(done) {
    // usage_source === "server" 才算数；"none" 只记调用次数，token 不掺估算值
    const reported = !!done && done.usage_source === "server";
    const p = reported ? done.prompt_tokens || 0 : 0;
    const c = reported ? done.completion_tokens || 0 : 0;
    state.usage.calls += 1;
    state.usage.reported += reported ? 1 : 0;
    state.usage.prompt += p;
    state.usage.completion += c;
    const model = (done && done.model) || "—";
    const row = state.usage.byModel[model] || { calls: 0, reported: 0, prompt: 0, completion: 0 };
    row.calls += 1;
    row.reported += reported ? 1 : 0;
    row.prompt += p;
    row.completion += c;
    state.usage.byModel[model] = row;
    emit("usage:changed");
  }

  function setStatus(text, kind) {
    state.ui.status = { text: text || "", kind: kind || "" };
    emit("status:changed");
  }

  /* ------------------------------------------------------------------ 导出 */

  function setMemory(list) {
    state.memory = { items: (list && list.items) || [], doc: (list && list.doc) || "" };
    emit("memory:changed");
    return state.memory;
  }

  /** 重新拉取长期记忆清单。
   *
   *  读失败时**如实呈现"空"**而不是保留上一次的缓存 —— 否则界面会显示一份
   *  已经不存在的记忆，用户点"删除"还会得到"条目不存在"这种莫名其妙的错。
   */
  async function memoryRefresh() {
    const d = state.activeDoc();
    try {
      setMemory(await ipc.invoke("ai_memory_list", { id: d ? d.id : "" }));
    } catch (e) {
      setMemory(null);
    }
    return state.memory;
  }

  /** 新增或更新一条（同 id 即更新）。失败会把错误抛给调用方 —— 上限/空内容要能说出来。 */
  async function memorySave(entry) {
    const d = state.activeDoc();
    return setMemory(await ipc.invoke("ai_memory_save", { id: d ? d.id : "", entry }));
  }

  async function memoryDelete(entry) {
    const d = state.activeDoc();
    return setMemory(await ipc.invoke("ai_memory_delete", { id: d ? d.id : "", entry }));
  }

  async function memoryClear(kind) {
    const d = state.activeDoc();
    return setMemory(await ipc.invoke("ai_memory_clear", { id: d ? d.id : "", kind: kind || "all" }));
  }

  async function exportWrite(path, base64) {
    return ipc.invoke("export_write", { path, base64 });
  }

  /* ------------------------------------------------------------------ 对外 */

  Object.assign(state, {
    on,
    emit,
    load,
    applyThemeAttrs,
    patchSettings,
    upsertDoc,
    applyResult,
    refreshRecent,
    dropRecent,
    newDoc,
    openPaths,
    saveDoc,
    closeDoc,
    activateDoc,
    setBody,
    setBodyNow,
    flushBody,
    setCaret,
    setViewMode,
    setLayout,
    setLook,
    setFontSize,
    palette,
    schemeOf,
    setScheme,
    paint,
    clearPalette,
    scanPalette,
    refreshDerived,
    refreshIssues,
    refreshOutline,
    refreshScope,
    issueTotals,
    pushOutput,
    pushConvert,
    addUsage,
    setStatus,
    exportWrite,
    memoryRefresh,
    memorySave,
    memoryDelete,
    memoryClear,
    // 工作区 / 文件系统 / 搜索（第 4 步）
    bindEvents,
    loadWorkspace,
    applyWorkspace,
    openFolder,
    refreshWorkspace,
    closeWorkspace,
    revealPath,
    reloadDoc,
    resolveConflict,
    runSearch,
    cancelSearch,
    openSearchHit,
    syncSession,
    newWorkspaceFile,
    renameWorkspaceEntry,
    deleteWorkspaceEntry,
    cloudRefresh,
    cloudLogin,
    cloudLogout,
    cloudDocs,
    cloudFolders,
    cloudFolderCreate,
    cloudSaveActive,
    cloudOpenDoc,
    cloudDeleteDoc,
    refreshGatewayModels,
  });

  // 系统主题变化时（未显式锁定）跟随
  if (window.matchMedia) {
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const handler = () => {
      if (state.settings && state.settings.theme === "auto") applyThemeAttrs();
    };
    if (mq.addEventListener) mq.addEventListener("change", handler);
    else if (mq.addListener) mq.addListener(handler);
  }
})();
