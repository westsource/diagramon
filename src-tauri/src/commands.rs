//! 命令层：前端 `invoke` 的落点。
//!
//! 命名与载荷**逐字段对齐** `crates/app-ipc/src/lib.rs`（那里是唯一真源）。
//! 这里只做三件事：校验入参、动状态、必要时派任务；业务逻辑一律下沉到 `app-core` / `ai`。
//!
//! **返回值约定**：`async` 命令**一律返回有意义的值**（bool/String/结构体），
//! 不许返回 `Result<(), _>` —— `async` + 单元类型 `Ok(())` 的响应会被
//! WebView2/wry 静默丢弃，前端 `await` 永不结算且无任何报错（真机实测，
//! 曾让 AI 对话整条链路卡死）。`sync` 命令返回 `()` 没问题。
//!
//! **参数命名约定**：命令参数一律**单个词**（`id` / `path` / `name` / `req`）。
//! Tauri 会对命令参数做驼峰↔下划线转换，多词参数一旦两侧不一致就只在真机上炸
//! （报 "invalid args"，测试里看不见）。单词参数没有这个坑。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use app_ipc::{
    events, AiAgentStep, AiChatRequest, AiContextFile, AiDelta, AiDone, AiFailed, AiIntent, AiModel,
    AiThinking, IntentClassifyRequest, IntentClassifyResult,
    AppInfo, ConvMeta, Conversation, ConversationTurn, ConvertOutcome, ConvertRequest, DevFlags, Doc,
    DocKind, FormatId, FormatOutcome, FormatRequest,
    Issue, MemoryEntry, MemoryList, MemoryScope, MemoryState, OutlineGroup, PaletteApplyReq,
    PaletteApplyRes, PaletteClearReq, PaletteScan, Session as SessionPayload, Settings, ViewMode,
};
use base64::Engine as _;
use tauri::{AppHandle, Emitter, State};

use crate::state::{credential_key, now_ms, AppState};

type R<T> = Result<T, String>;

/* ---------------- 应用信息与设置 ---------------- */

#[tauri::command]
pub fn app_info(state: State<'_, Arc<AppState>>) -> AppInfo {
    // 前端起来的第一件事就是拉 app_info —— 这行日志等于"前端活着的证据"
    #[cfg(debug_assertions)]
    eprintln!("diagramon|app_info|called");
    AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        platform: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        formats: app_core::format::registry(),
        limits: app_core::guard::limits(),
        dev: dev_flags(&state.paths),
        palettes: app_core::palette::infos(),
    }
}

/// 开发开关：按环境变量如实声明（见 `crate::selftest_report` 与 `debug_browser_args`）。
///
/// `debug_port` 只对开发/验收构建如实（审计 2026-11-03 L-8）：发布版既不认那个环境变量，
/// 也就没有端口可报 —— 否则等于主动把"无鉴权 CDP 端点在哪"告诉页面里的脚本。
fn dev_flags(paths: &platform::AppPaths) -> DevFlags {
    DevFlags {
        selftest_report: crate::selftest_report(paths),
        debug_port: if crate::dev_build() {
            std::env::var(app_ipc::ENV_DEBUG_PORT)
                .ok()
                .and_then(|v| v.trim().parse::<u16>().ok())
        } else {
            None
        },
        mock: false,
    }
}

#[tauri::command]
pub fn settings_get(state: State<'_, Arc<AppState>>) -> Settings {
    let mut s = state.settings().clone();
    state.hydrate_models(&mut s);
    s
}

/// 局部更新：前端只发它改动的字段，其余原样保留（见 app-core::settings::apply_patch）。
#[tauri::command]
pub fn settings_patch(state: State<'_, Arc<AppState>>, patch: serde_json::Value) -> R<Settings> {
    let before = state.settings().clone();
    let mut s = before.clone();
    app_core::settings::apply_patch(&mut s, patch)?;
    state.persist_settings(&s)?;
    *state.settings() = s.clone();
    invalidate_keys_on_base_url_change(state.inner(), &before, &s);
    state.hydrate_models(&mut s);
    Ok(s)
}

/// 上游地址一改，那把密钥立刻作废（审计 2026-11-03 M-4）。
///
/// `settings_patch` 是一次深合并，任何 `Settings` 字段都能被一次调用改写 ——
/// 包括 `ai.providers[].base_url` 与 `cloud.base_url`。`commands.rs` 里那句
/// "已保存的供应商**只信 settings 里的地址**"防的是"密钥被改地址后发到别的主机"，
/// 但防线设在"读 settings"上，而 settings 本身可写 ⇒ 守卫被绕开：
/// 把 `base_url` 改到攻击者主机，用户下次对话时 `resolve_target` 从 DPAPI 取出
/// **真密钥**发过去，云端则是 `Authorization: Bearer <access token>`。
///
/// 正确做法不是禁止改地址（用户本来就能在设置里改，BYOK 的地址是用户自己填的），
/// 而是**地址变了就要求重填密钥**：密钥与地址是一对，换地址等于换信任对象。
fn invalidate_keys_on_base_url_change(
    state: &AppState,
    before: &app_ipc::Settings,
    after: &app_ipc::Settings,
) {
    let old: std::collections::HashMap<&str, &str> = before
        .ai
        .providers
        .iter()
        .map(|p| (p.id.as_str(), p.base_url.as_str()))
        .collect();
    for p in &after.ai.providers {
        if let Some(prev) = old.get(p.id.as_str()) {
            if *prev != p.base_url {
                let _ = state.creds.delete(&crate::state::provider_credential_key(&p.id));
                eprintln!(
                    "diagramon|provider-url-changed|{}|{} -> {}|密钥已作废",
                    p.id, prev, p.base_url
                );
            }
        }
    }
    // 模型级旧密钥同理（审计 2026-12-07 CMD-1）：`resolve_target` 在模型没有供应商时
    // 回退用 `model.base_url` + `ai-model:<id>` 旧键 —— 只改 models[].base_url 而不动
    // providers，原修复零反应，真密钥照样外发。
    let old_models: std::collections::HashMap<&str, &str> = before
        .ai
        .models
        .iter()
        .map(|m| (m.id.as_str(), m.base_url.as_str()))
        .collect();
    for m in &after.ai.models {
        if let Some(prev) = old_models.get(m.id.as_str()) {
            if *prev != m.base_url {
                let _ = state.creds.delete(&credential_key(&m.id));
                eprintln!(
                    "diagramon|model-url-changed|{}|{} -> {}|旧模型密钥已作废",
                    m.id, prev, m.base_url
                );
            }
        }
    }
    // 意图判定的自定义端点同理（审计 2026-12-07 CMD-1）：`ai_resolve_intent` 的 custom
    // 分支拿 `intent-classifier` 密钥配 `ai.intent.base_url` 直接发出去 —— 地址一改，
    // 那把密钥必须作废。
    if before.ai.intent.base_url != after.ai.intent.base_url {
        let _ = state
            .creds
            .delete(&crate::state::provider_credential_key("intent-classifier"));
        eprintln!(
            "diagramon|intent-url-changed|{} -> {}|意图判定密钥已作废",
            before.ai.intent.base_url, after.ai.intent.base_url
        );
    }
    // 云网关同理：地址换了，access / refresh 令牌都不该继续带着走。
    if before.cloud.base_url != after.cloud.base_url
        || before.cloud.api_base != after.cloud.api_base
    {
        let _ = state.creds.delete(crate::state::CLOUD_ACCESS_KEY);
        let _ = state.creds.delete(crate::state::CLOUD_REFRESH_KEY);
        eprintln!("diagramon|cloud-url-changed|云会话已作废");
    }
}

/// 显式退出（菜单「退出」/ Ctrl+Q / 托盘「退出」）：整个应用结束。
///
/// 不走 `ipc.win.close()` 是因为 CloseRequested 分不清来源 —— 那条路会被
/// `close_to_tray` 拦成"隐藏到托盘"，菜单里点退出却把窗口藏起来是错的。
/// sync 命令返回 `()` 没问题（见文件头返回值约定）。
#[tauri::command]
pub fn app_exit(app: AppHandle) {
    app.exit(0);
}

/* ---------------- 会话与文档 ---------------- */

#[tauri::command]
pub fn session_get(state: State<'_, Arc<AppState>>) -> SessionPayload {
    state.session().payload()
}

#[tauri::command]
pub fn doc_new(state: State<'_, Arc<AppState>>, format: FormatId) -> Doc {
    state.session().new_doc(format)
}

/// 打开文件后的统一收尾：恢复「按文件记着的渲染选项」+ 记一条「最近打开」。
///
/// 两条打开入口（`doc_open_paths` 与单实例/命令行 `open_cli_files`）共用这一份 ——
/// 各写一遍必然漂，而"命令行打开的文件不记得上次选的布局"这种漂法只在真机上才看得见。
pub(crate) fn after_open_file(state: &AppState, id: &str) {
    let (path, name, format) = {
        let s = state.session();
        let Some(d) = s.get(id) else { return };
        let Some(path) = d.path.clone() else { return };
        (path, d.name.clone(), d.format)
    };
    // 上次给这个文件选的显示样式 / 布局：打开即恢复（没记过就按默认）。
    // 过滤按**此刻的格式**做：文件改过扩展名时格式变了，旧值可能已经不合法。
    let remembered = state.render_opts().get(&path).map(|o| o.sanitized(format));
    if let Some(opts) = remembered {
        state.session().restore_render_opts(id, &opts);
    }
    state.remember_recent(&path, &name, format);
}

/// 取走第二个实例转交、前端尚未接手的文件（见 `AppState::pending_opens`）。
#[tauri::command]
pub fn take_pending_opens(state: State<'_, Arc<AppState>>) -> Vec<String> {
    state.take_pending_open_paths()
}

#[tauri::command]
pub fn doc_open_paths(state: State<'_, Arc<AppState>>, paths: Vec<String>) -> SessionPayload {
    // 只认注册过的图表扩展名（审计 2026-11-03 H-5）。
    //
    // CLI/单实例入口一直走 `diagram_files()` 过滤（那是 F-5 的修复），**IPC 入口却一条
    // 都没过滤** —— 同一条不变式漏在了另一条路上。而这个命令返回的 `Doc.body` 是**全文**
    // （`SessionPayload.docs[]`），于是 `doc_open_paths(["C:/Users/<u>/.ssh/id_rsa"])`
    // 一次调用就能把任意 UTF-8 文本文件读回前端，再借承载页（无 CSP）外传。
    // 拒掉的路径如实进 `failed`，由下面的日志与前端提示说出来 —— 不静默丢。
    let (accepted, rejected): (Vec<String>, Vec<String>) = paths
        .into_iter()
        .partition(|p| app_core::workspace::is_open_ext(&ext_of(p)));
    let (opened, mut failed) = state.session().open_paths(&accepted);
    for p in rejected {
        failed.push((p, "不是注册的图表扩展名".to_string()));
    }
    for id in &opened {
        after_open_file(state.inner(), id);
    }
    if !failed.is_empty() {
        // 打开失败要出声：静默吞掉会让用户以为"点了没反应"
        let detail = failed
            .iter()
            .map(|(p, e)| format!("{p}（{e}）"))
            .collect::<Vec<_>>()
            .join("；");
        eprintln!("diagramon|open-failed|{detail}");
    }
    state.session().payload()
}

/// 取扩展名（小写、不带点）。没有扩展名时返回空串。
fn ext_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

#[tauri::command]
pub fn doc_activate(state: State<'_, Arc<AppState>>, id: String) -> R<SessionPayload> {
    if !state.session().activate(&id) {
        return Err(format!("文档不存在：{id}"));
    }
    Ok(state.session().payload())
}

#[tauri::command]
pub fn doc_close(state: State<'_, Arc<AppState>>, id: String) -> R<SessionPayload> {
    if !state.session().close(&id) {
        return Err(format!("文档不存在：{id}"));
    }
    // 用户明确关掉了这个文档 ⇒ 它的草稿也该消失（"不保存"是一种表达）
    state.cancel_autosave(&id);
    app_core::recovery::remove(&state.recovery_dir, &id);
    Ok(state.session().payload())
}

#[tauri::command]
/// 退出前同步把当前所有「未保存草稿」写进草稿仓。
///
/// 正常退出保留草稿；`hold` 的文档（AI 应用/转换产物本身）不写，保持"只进内存"。
/// 返回实际写入的份数。
pub fn drafts_flush(state: State<'_, Arc<AppState>>) -> R<usize> {
    let docs: Vec<Doc> = {
        let s = state.session();
        s.payload()
            .docs
            .into_iter()
            .filter(|d| d.kind == DocKind::Draft && d.dirty && !s.is_held(&d.id))
            .collect()
    };
    let mut n = 0usize;
    for d in docs {
        let id = d.id.clone();
        app_core::recovery::save(
            &state.recovery_dir,
            &app_core::recovery::Draft {
                id: id.clone(),
                name: d.name,
                format: d.format,
                body: d.body,
            },
        )
        .map_err(|e| e.to_string())?;
        state.cancel_autosave(&id);
        n += 1;
    }
    Ok(n)
}

/// 显式「退出并丢弃草稿」：删掉当前会话所有文档的草稿文件并取消计时。
///
/// 已保存文件本来就不该有草稿；一起删是为了清掉旧版本遗留物。
#[tauri::command]
pub fn drafts_discard(state: State<'_, Arc<AppState>>) -> R<usize> {
    let ids: Vec<String> = {
        let s = state.session();
        s.payload().docs.into_iter().map(|d| d.id).collect()
    };
    for id in &ids {
        state.cancel_autosave(id);
        app_core::recovery::remove(&state.recovery_dir, id);
    }
    Ok(ids.len())
}

/// 自检专用：某份文档的草稿文件是否存在。生产环境拒绝调用。
#[tauri::command]
pub fn drafts_probe(state: State<'_, Arc<AppState>>, id: String) -> R<bool> {
    if !crate::selftest_on() {
        return Err("drafts_probe 只在自检里可用".into());
    }
    Ok(app_core::recovery::exists(&state.recovery_dir, &id))
}

/// 云端文档落成本地身份：`kind = Cloud`，清掉可能刚排上的草稿／计时。
///
/// 只对**无本地路径**的文档生效；已保存到本地的文件（`File`）保持原样 ——
/// 它们另有一份本地副本，云端保存不该把本地脏标清掉。
///
/// `name` = 云端文档名（打开 / 保存到云端时服务端给的）。**必须在这里落进 Rust 侧**：
/// 云端文档不是从路径推名字的，`doc_new` 给的是「未命名-N.ext」；而任何 Session 形响应
/// 都会整组替换前端的 `state.docs`，名字只写在前端对象上，切一次标签页就变回「未命名」。
#[tauri::command]
pub fn doc_mark_cloud(
    state: State<'_, Arc<AppState>>,
    id: String,
    name: Option<String>,
) -> R<Doc> {
    let mut s = state.session();
    let pathless = s.get(&id).ok_or_else(|| format!("文档不存在：{id}"))?.path.is_none();
    if !pathless {
        return s.get(&id).cloned().ok_or_else(|| format!("文档不存在：{id}"));
    }
    if let Some(n) = name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        s.set_name(&id, n);
    }
    s.set_kind(&id, DocKind::Cloud);
    let doc = s
        .commit_saved(&id, None)
        .ok_or_else(|| format!("文档不存在：{id}"))?;
    drop(s);
    state.cancel_autosave(&id);
    app_core::recovery::remove(&state.recovery_dir, &id);
    Ok(doc)
}

#[tauri::command]
/// 改正文。返回"现在是否脏"，前端据此显示/清除标签页上的脏标。
///
/// `hold = true` 表示这次改动**只留在缓冲区**：不参与自动保存、也不进草稿仓，并撤掉
/// 已排定的那次。给"程序生成、先看看效果"的动作（AI 应用、格式转换产物、打开文件补配色）用。
///
/// 排表规则按 `DocKind` 分流：
/// * `Draft`（未保存草稿）：**总是**排表 → 到点写草稿仓，和 `editor.autosave` 无关；
/// * `File`（本地文件）：只有 `editor.autosave` 开启才排表 → 到点写回原文件；
/// * `Cloud`（云端文档）：不排表。
/// `hold` 对所有类型都优先：只进内存，退出/崩溃即丢。
pub fn doc_set_body(
    state: State<'_, Arc<AppState>>,
    id: String,
    body: String,
    hold: Option<bool>,
) -> R<bool> {
    let held = hold.unwrap_or(false);
    let mut s = state.session();
    if !s.set_body(&id, body) {
        return Err(format!("文档不存在：{id}"));
    }
    s.set_hold(&id, held);
    let dirty = s.get(&id).map(|d| d.dirty).unwrap_or(false);
    let kind = s.get(&id).map(|d| d.kind).unwrap_or(DocKind::Draft);
    drop(s);
    let autosave_on = state.settings().editor.autosave;
    let should_schedule = !held
        && (kind == DocKind::Draft || (kind == DocKind::File && autosave_on));
    if should_schedule {
        // 计时归 Rust：正文一改就重新起表。
        state.mark_autosave(&id);
    } else {
        state.cancel_autosave(&id);
    }
    Ok(dirty)
}

/// 从磁盘重读（watcher 报"外部改过了"且本地没未保存改动时走这条）。
#[tauri::command]
pub fn doc_reload(state: State<'_, Arc<AppState>>, id: String) -> R<Doc> {
    state
        .session()
        .reload(&id)
        .ok_or_else(|| format!("读不到磁盘内容（文件被删了或读不动）：{id}"))
}

#[tauri::command]
pub fn doc_set_caret(state: State<'_, Arc<AppState>>, id: String, line: u32, col: u32) -> R<()> {
    if !state.session().set_caret(&id, line, col) {
        return Err(format!("文档不存在：{id}"));
    }
    Ok(())
}

/// 视图模式（源码 / 分屏 / 预览）。返回**文档**（契约：单文档变更 → Doc）——
/// 早先返回的是 Session，前端 `upsertDoc` 拿到的对象没有 `id`，于是要么被忽略、
/// 要么（旧版没有 id 守卫时）把整个 Session 塞进 `state.docs`。
/// 「关掉『记住每个标签页视图模式』时其它标签一起跟」是**前端**的事（`state.setViewMode`）。
#[tauri::command]
pub fn doc_set_view_mode(state: State<'_, Arc<AppState>>, id: String, mode: ViewMode) -> R<Doc> {
    let mut s = state.session();
    // 画布型没有分屏：**拒绝**而不是悄悄改成预览（静默改写会把前端多出来的控件藏起来）
    if !s.set_view_mode(&id, mode) {
        return Err(format!("这个格式没有分屏 / 源码视图，只有预览：{id}"));
    }
    s.get(&id).cloned().ok_or_else(|| format!("文档不存在：{id}"))
}

/// 改完渲染选项后的统一收尾：把当前选项**按路径**记下来（下次打开这个文件恢复它），
/// 再把文档回给前端。
///
/// 返回值是文档本身（契约：单文档变更 → Doc）。早先这两条命令返回 `bool`，而前端
/// `if (doc) upsertDoc(doc)` —— `true` 于是被当成文档塞进 `state.docs`（真机上会多出
/// 一个空标签页，探针看不见：mock 后端返回的是 Doc）。
fn commit_render_opt(state: &AppState, id: &str) -> R<Doc> {
    let (doc, format) = {
        let s = state.session();
        let d = s.get(id).ok_or_else(|| format!("文档不存在：{id}"))?;
        (d.clone(), d.format)
    };
    // 未落盘文档没有稳定身份（路径），没处可记 —— 保存时 `save_to` 会按新路径记上
    if let Some(path) = doc.path.clone() {
        let opts = app_core::render_opts::DocOpts {
            look: doc.look.clone(),
            layout: doc.layout.clone(),
            scheme: doc.scheme.clone(),
            font_size: doc.font_size,
        };
        state.remember_render_opts(None, &path, opts.sanitized(format));
    }
    Ok(doc)
}

#[tauri::command]
pub fn doc_set_layout(state: State<'_, Arc<AppState>>, id: String, layout: String) -> R<Doc> {
    // 合法布局由注册表说了算（DOT 六个 / D2 三个 / Mermaid 两个）；不认的值明确报错，
    // 而不是悄悄忽略 —— 前端只提供注册表里的值，走到这里说明两侧契约漂了。
    if !state.session().set_layout(&id, layout.clone()) {
        return Err(format!("这个格式没有布局引擎「{layout}」"));
    }
    commit_render_opt(state.inner(), &id)
}

/// 文档级配色色系。`scheme = null` → 跟随设置里的默认；`""` → 这份文档不上自动色。
///
/// 只改文档上的选择（并按路径记住），**不碰正文** —— 上色由前端调 `palette_apply`
/// 拿到新正文后自己写回，这样"选色系"和"改文档"是两步，能各自单独撤销/确认。
#[tauri::command]
pub fn doc_set_scheme(
    state: State<'_, Arc<AppState>>,
    id: String,
    scheme: Option<String>,
) -> R<Doc> {
    if !state.session().set_scheme(&id, scheme) {
        return Err("色系不存在，或该文档不接受配色".to_string());
    }
    commit_render_opt(state.inner(), &id)
}

/// 按色系把一份正文重排成带色的正文（确定性的纯函数，不读也不改会话）。
///
/// 前端在两个地方用它：①「配色」菜单选中某个色系 → 拿到新正文写回文档；
/// ② AI 把代码应用进编辑器之前 → 把模型写的角色标记展开成色值。
#[tauri::command]
pub fn palette_apply(req: PaletteApplyReq) -> R<PaletteApplyRes> {
    app_core::palette::apply(&req.body, req.format, &req.palette, req.dark, req.edges, req.mode)
}

/// 打开文档时的配色探测：已经烘焙过就照它，否则给一个"看起来适合"的色系。
///
/// 纯函数、不联网、不写任何东西 —— 所以可以在打开文件时放心调用。
#[tauri::command]
pub fn palette_probe(req: PaletteClearReq) -> app_ipc::PaletteProbe {
    app_core::palette::probe(&req.body, req.format)
}

/// 源码窗格的"行 → 角色"标注（纯函数：只回答"这一行的节点会被染成什么色"）。
#[tauri::command]
pub fn palette_annotate(req: PaletteClearReq) -> Vec<app_ipc::PaletteLine> {
    app_core::palette::annotate(&req.body, req.format, req.dark)
}

/// 体检：我们那块之外还剩多少处颜色痕迹 + 结构签名（给"无"的 AI 清洗用）。
#[tauri::command]
pub fn palette_scan(req: PaletteClearReq) -> PaletteScan {
    app_core::palette::scan(&req.body, req.format)
}

/// 清除配色：把程序生成的那一段整块删掉（手写样式不动）。
///
/// 与「关闭自动配色」是两件事：关掉只是不再上色，已经写进去的 `classDef` 会一直留着。
#[tauri::command]
pub fn palette_clear(req: PaletteClearReq) -> PaletteApplyRes {
    app_core::palette::clear(&req.body, req.format)
}

#[tauri::command]
pub fn doc_set_look(state: State<'_, Arc<AppState>>, id: String, look: String) -> R<Doc> {
    // 同上：外观模式（auto / classic / neo / handDrawn）只在 Mermaid 上存在
    if !state.session().set_look(&id, look.clone()) {
        return Err(format!("这个格式没有外观模式「{look}」"));
    }
    commit_render_opt(state.inner(), &id)
}

/// 文档级图表字号：`size = null` → 跟随设置；`0` → 不干预；`1..=48` → 统一 px。
///
/// 与布局 / 外观同一套：文档级选择按文件路径记住（`render-opts.json`），
/// 设置里的 `editor.diagram_font_size` 只是全局默认。
#[tauri::command]
pub fn doc_set_font_size(state: State<'_, Arc<AppState>>, id: String, size: Option<u16>) -> R<Doc> {
    if !state.session().set_font_size(&id, size) {
        return Err("这个格式没有文档级字号，或字号超出 0–48".to_string());
    }
    commit_render_opt(state.inner(), &id)
}

/// 把一个外部文件读成 AI 上下文（拖进对话框 / 手填全路径都走这条）。
///
/// 上限、二进制与编码判定都在 `app_core::context_file`（带单测）：这里只转发。
/// **不受"限制在工作区内"约束** —— 那个开关管的是写路径，读用户自己指名的参考文件
/// 不该被它拦住。
#[tauri::command]
pub fn file_read_text(path: String) -> R<AiContextFile> {
    app_core::context_file::read(Path::new(&path))
}

#[tauri::command]
pub fn doc_issues(state: State<'_, Arc<AppState>>, id: String) -> R<Vec<Issue>> {
    let s = state.session();
    let d = s.get(&id).ok_or_else(|| format!("文档不存在：{id}"))?;
    if !FORMAT_LINT_ENABLED {
        return Ok(Vec::new());
    }
    Ok(app_core::lint::issues(d.format, &d.body))
}

/// 设置里关掉校验时，前端拿到的就是空列表（开关在 UI 上，判定在这里）。
const FORMAT_LINT_ENABLED: bool = true;

#[tauri::command]
pub fn doc_outline(state: State<'_, Arc<AppState>>, id: String) -> R<Vec<OutlineGroup>> {
    let s = state.session();
    let d = s.get(&id).ok_or_else(|| format!("文档不存在：{id}"))?;
    Ok(app_core::outline::outline(d.format, &d.body))
}

#[tauri::command]
pub fn doc_scope(state: State<'_, Arc<AppState>>, id: String) -> R<String> {
    let s = state.session();
    let d = s.get(&id).ok_or_else(|| format!("文档不存在：{id}"))?;
    Ok(app_core::scope::current_scope(d.format, &d.body, d.caret_line))
}

/// 原子写：先写临时文件再 rename —— 写一半断电也不会留下半个文件。
///
/// 临时名用**追加后缀**而不是 `with_extension`：`with_extension` 会替换原扩展名
/// （`a.drawio` → `a.dgm-tmp`），同目录下 `foo.mmd` 与 `foo.drawio` 并存且同时
/// 保存时会互踩同一份临时文件。`a.mmd.dgm-tmp` 的扩展名是 `dgm-tmp`，
/// watcher 的 `is_open_ext` 过滤天然忽略它。
pub(crate) fn atomic_write(path: &Path, contents: &str) -> R<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "路径没有文件名".to_string())?;
    let tmp = path.with_file_name(format!("{file_name}.dgm-tmp"));
    std::fs::write(&tmp, contents).map_err(|e| format!("写入失败：{e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("落盘失败：{e}"))
}

#[tauri::command]
pub fn doc_save(state: State<'_, Arc<AppState>>, id: String) -> R<Doc> {
    let path = {
        let s = state.session();
        let d = s.get(&id).ok_or_else(|| format!("文档不存在：{id}"))?;
        d.path.clone()
    };
    let path = path.ok_or_else(|| "这个文档还没有保存位置，请先「另存为」".to_string())?;
    save_to(state.inner(), &id, Path::new(&path))
}

#[tauri::command]
pub fn doc_save_as(state: State<'_, Arc<AppState>>, id: String, path: String) -> R<Doc> {
    save_to(state.inner(), &id, Path::new(&path))
}

fn save_to(state: &AppState, id: &str, path: &Path) -> R<Doc> {
    // fs scope：开了"限制在工作区内"时，这里是唯一的守门点
    state.check_writable(path)?;
    // 另存为也只能写图表文件（审计 2026-11-03 M-3）。
    //
    // F-3 的扩展名白名单只加在了 `export_write` 上，`save_to` 一条都没有：而
    // `doc_new` → `doc_set_body`（任意字节）→ `doc_save_as(…/Startup/x.bat)` 就是
    // **任意内容任意路径写**（登录项持久化）。原注释说"另存为走系统对话框是用户本人的
    // 授权"—— 但命令层分不出"对话框给的路径"和"脚本编的路径"，而 F-2/F-3 的整个前提
    // 正是"webview 侧被注入脚本"。这条命令本来就只该写图表文件。
    if !app_core::workspace::is_open_ext(&ext_of(&path.to_string_lossy())) {
        return Err(format!(
            "另存为只支持图表文件（{}），不能写：{}",
            app_core::workspace::OPEN_EXTS.join(" / "),
            path.display()
        ));
    }
    refuse_config_dirs(state, path)?;
    // 旧会话身份要在 commit_saved **之前**抓：commit 之后 `path` 已经变了。
    // 未保存文档 → draft 键；已有路径的文档（另存为）→ 旧路径的文档键。
    let (old_key, old_path) = {
        let s = state.session();
        let d = s.get(id).ok_or_else(|| format!("文档不存在：{id}"))?;
        (app_core::conversations::key_for(d.path.as_deref(), id), d.path.clone())
    };
    let body = {
        let s = state.session();
        s.get(id).ok_or_else(|| format!("文档不存在：{id}"))?.body.clone()
    };
    atomic_write(path, &body)?;
    let saved = state
        .session()
        .commit_saved(id, Some(path))
        .ok_or_else(|| format!("文档不存在：{id}"))?;
    // 落了盘：autosave 的倒计时取消，草稿仓里那份也没用了
    state.cancel_autosave(id);
    app_core::recovery::remove(&state.recovery_dir, id);
    // 会话跟着文件走：把旧键下的会话迁到新键。另存为也要迁，否则历史留在旧文件上、
    // 新文件打开是空的 —— 用户会认为"另存为把对话弄丢了"。迁移失败不影响保存本身。
    let path_text = path.to_string_lossy().to_string();
    let new_key = app_core::conversations::doc_key(&path_text);
    if let Err(e) =
        app_core::conversations::migrate(&state.paths.conversations_dir(), &old_key, &new_key, Some(&path_text))
    {
        eprintln!("diagramon|conv-migrate|{e}");
    }
    state.remember_recent(
        saved.path.as_deref().unwrap_or_default(),
        &saved.name,
        saved.format,
    );
    // 「按文件记着」的渲染选项也跟着文件走：另存为把旧路径的记录挪到新路径（旧路径不留在原地），
    // 首次保存的文档则把这次的选择记在新路径上 —— 否则"另存为之后外观/布局又回到默认"。
    let opts = state.session().render_opts(id); // 先取值再放手（不把会话锁带进落盘那段）
    if let Some(opts) = opts {
        state.remember_render_opts(
            old_path.as_deref(),
            saved.path.as_deref().unwrap_or_default(),
            opts.sanitized(saved.format),
        );
    }
    Ok(saved)
}

/// 导出允许的扩展名（小写）。**白名单而非黑名单**：这条命令的路径来自前端，
/// 万一 webview 侧被注入脚本（审计 F-2 的前提），不能让它借这里往磁盘投
/// 可执行物（.exe/.bat/.ps1/.hta/…）。
///
/// 真正对用户的有三样：`png` / `svg`（`ui/js/preview.js` 的导出）与 `md`
/// （`ui/js/dialogs.js` 的「导出 Markdown」，路径来自保存对话框）。
const EXPORT_EXTS_USER: &[&str] = &["png", "jpg", "jpeg", "svg", "webp", "md"];

/// **仅真机自检**使用的扩展名（审计 2026-11-03 M-2）。
///
/// `.json` 是真机自检的报告落盘、`.mmd` 是自检造工作区用的演示文件
/// （见 `ui/js/main.js`）。它们曾经和用户那三样混在同一个白名单里 ——
/// 而 `paths.settings_file()` 就是 `config_dir/settings.json`，于是任意同源脚本
/// 可以用一条 `export_write` **整份覆盖应用设置**：把 `ai.providers[].base_url`
/// 改到攻击者主机，下次对话时 `resolve_target` 从 DPAPI 取出真密钥发过去。
/// 现在只有 `DIAGRAMON_SELFTEST=1` 时才放行这两种。
const EXPORT_EXTS_SELFTEST: &[&str] = &["json", "mmd"];

/// 拒绝写进应用自己的配置/数据目录（审计 2026-11-03 M-2）。
///
/// 白名单只能按扩展名挡，挡不住"写对目录"：`settings.json` / `conversations/*.json` /
/// `memory/*.json` / `render_opts.json` 全是 `.json`。合法导出没有任何理由落在这里。
fn refuse_config_dirs(state: &AppState, path: &Path) -> R<()> {
    let parent = path.parent().unwrap_or(path);
    let real_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    for dir in [&state.paths.config_dir, &state.paths.data_dir] {
        let real_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        if real_parent == real_dir || real_parent.starts_with(&real_dir) {
            return Err(format!(
                "不能写进应用自己的配置目录：{}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// 导出：把前端渲染好的图片（base64）落到用户选的路径。
#[tauri::command]
pub fn export_write(
    state: State<'_, Arc<AppState>>,
    path: String,
    base64: String,
) -> R<String> {
    let payload = match base64.split_once(",") {
        // 容忍 data URL 前缀
        Some((head, tail)) if head.starts_with("data:") => tail.to_string(),
        _ => base64,
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .map_err(|e| format!("图片数据不是合法 base64：{e}"))?;
    let p = PathBuf::from(&path);
    // 扩展名白名单（审计 F-3 + 2026-11-03 M-2）：用户那三样恒放行，
    // 自检用的 `.json` / `.mmd` 只在自检开关打开时放行。
    let ext = ext_of(&path);
    let ext_ok = EXPORT_EXTS_USER.contains(&ext.as_str())
        || (crate::selftest_on() && EXPORT_EXTS_SELFTEST.contains(&ext.as_str()));
    if !ext_ok {
        return Err(format!(
            "导出只支持 {} 格式，不能写：{path}",
            EXPORT_EXTS_USER.join(" / ")
        ));
    }
    refuse_config_dirs(state.inner(), &p)?;
    state.check_writable(&p)?;
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    std::fs::write(&p, bytes).map_err(|e| format!("写入失败：{e}"))?;
    Ok(path)
}

/// 调试通道：前端把"我走到哪一步"打到 stdout。
///
/// 为什么需要它：WebView 里的 `console.log` 在真机上没人看得见（本机还不能开 CDP），
/// 而"卡在哪一步"是排查白窗/卡死的第一件事。自检与故障排查都靠它。
#[tauri::command]
pub fn debug_note(text: String) {
    eprintln!("diagramon|note|{text}");
}

/* ---------------- 格式转换 ---------------- */

/// 格式转换。
///
/// 先问 `plan()`：**Rust 能算的就直接算**；引擎型的两个方向回一个带 `engine` 的空结果
/// （附原因），由前端把源码交给承载页 —— 不把「不是 Rust 的活」当成错误。
#[tauri::command]
pub fn convert_text(req: ConvertRequest) -> Result<ConvertOutcome, String> {
    // 带源码问一次：泳道图（`swimlane-beta`）不能转 drawio（见 `plan_for_source`）。
    let plan = app_core::convert::plan_for_source(req.from, req.to, &req.source)?;
    if matches!(plan.engine, app_core::convert::Engine::Rust) {
        let c = app_core::convert::convert(req.from, req.to, &req.source)?;
        return Ok(ConvertOutcome {
            engine: plan.engine.id().to_string(),
            body: c.body,
            notes: c.notes,
        });
    }
    Ok(ConvertOutcome {
        engine: plan.engine.id().to_string(),
        body: String::new(),
        notes: vec![plan.reason],
    })
}

/* ---------------- 源码格式化 ---------------- */

/// 重排空白。纯函数（不读文档状态）：前端拿到结果自己走 `doc_set_body`，
/// 与「应用配色」同一条落盘路径；探针也能直接调它。
#[tauri::command]
pub fn format_text(req: FormatRequest) -> FormatOutcome {
    app_core::formatter::format_body(req.format, &req.body)
}

/* ---------------- 凭据（密钥永不回传前端） ---------------- */

/// 写某个供应商的密钥。**键名唯一真源在 Rust**（`state::provider_credential_key`）。
#[tauri::command]
pub fn ai_provider_key_set(
    state: State<'_, Arc<AppState>>,
    provider_id: String,
    secret: String,
) -> R<()> {
    state
        .creds
        .set(&crate::state::provider_credential_key(&provider_id), secret.trim())
        .map_err(|e| e.to_string())
}

/// 删某个供应商的密钥（供应商被删掉时顺手清，别在凭据库里留孤儿）。
#[tauri::command]
pub fn ai_provider_key_delete(state: State<'_, Arc<AppState>>, provider_id: String) -> R<()> {
    state
        .creds
        .delete(&crate::state::provider_credential_key(&provider_id))
        .map_err(|e| e.to_string())
}

/// 拉取供应商的模型列表。`api_key` 只用于**尚未保存**的新供应商；已保存的传
/// `provider_id`，这里从凭据库取，前端拿不到密钥。
#[tauri::command]
pub async fn ai_provider_models(
    state: State<'_, Arc<AppState>>,
    provider: String,
    base_url: String,
    api_key: Option<String>,
    provider_id: Option<String>,
) -> R<Vec<String>> {
    // 已保存的供应商**只信 settings 里的地址**：避免一把已存密钥被改地址后发到别的主机。
    let (provider, base_url, key, session_header, session_key) = match provider_id.as_deref() {
        Some(id) => {
            let found = {
                let s = state.settings();
                s.ai
                    .providers
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| (p.provider.clone(), p.base_url.clone(), p.session_header))
            };
            let (kind, base, header) = found.ok_or_else(|| format!("供应商不存在：{id}"))?;
            let key = state
                .creds
                .get(&crate::state::provider_credential_key(id))
                .map_err(|e| e.to_string())?;
            let header = header || ai::provider::is_opencode_base(&base);
            (kind, base, key, header, id.to_string())
        }
        None => {
            let key = api_key.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let header = ai::provider::is_opencode_base(&base_url);
            (provider, base_url, key, header, "unsaved".to_string())
        }
    };
    let session_id = session_header.then(|| client_session_id(state.inner(), &session_key, "models"));
    let client = state.http_for_idle(ai::provider::idle_timeout_for("openai", None));
    ai::provider::list_models(
        &client,
        &provider,
        &base_url,
        key.as_deref(),
        session_header,
        session_id.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())
}

/* ---------------- AI ---------------- */

fn resolve_model(state: &AppState, model_id: &str) -> R<AiModel> {
    let s = state.settings();
    s.ai
        .models
        .iter()
        .find(|m| m.id == model_id)
        .cloned()
        .ok_or_else(|| format!("模型不存在：{model_id}（先在「AI 设置」里添加供应商）"))
}

/// 给需要会话头的上游生成**稳定**会话号：同一设备 + 同一文档 + 同一供应商每轮都相同，
/// 上游才能命中 prompt 缓存（OpenCode Go 的缓存读价远低于输入价）。
fn client_session_id(state: &AppState, provider_key: &str, scope: &str) -> String {
    let device = state.settings().cloud.device_id.clone();
    let who = if device.trim().is_empty() { "local" } else { device.trim() };
    let scope = if scope.trim().is_empty() { "no-doc" } else { scope };
    let seed = format!("diagramon:client:{who}:{scope}:{provider_key}");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, seed.as_bytes()).to_string()
}

/// 解析这次对话用哪个模型。**两条来源互不混用**，靠 id 前缀分流：
///   - `gw:<别名>` → 云网关（密钥 = 当前 access token，base_url 由服务地址推导）；
///   - 其它 → 本地 BYOK（`settings.ai.models`，密钥在凭据库）。
async fn resolve_target(state: &AppState, model_id: &str) -> R<ai::Resolved> {
    if let Some(alias) = model_id.strip_prefix(app_ipc::GATEWAY_MODEL_PREFIX) {
        return crate::cloud::gateway_resolved(state, alias).await;
    }

    let model = resolve_model(state, model_id)?;
    // **guard 只能活在这个块里**：下面 `client_session_id` 会再取一次 `state.settings()`，
    // 而它是 `std::sync::Mutex`（不可重入）—— 同一个线程二次加锁会**永久自锁**。
    // 一旦自锁，guard 永远不释放，之后**所有** `settings_*` 命令（连设置窗口）一起挂死。
    // 触发条件是 `session_header == true`，也就是 opencode.ai 那类地址：
    // 界面表现是 AI 面板"正在等待模型…"永不结束 + 设置窗口点不动（真机复现 2026-10-21）。
    let provider = {
        let s = state.settings();
        s.ai.providers.iter().find(|p| p.id == model.provider_id).cloned()
    };
    // 旧设置（没有供应商）：按模型行自带的字段继续可用。
    let (kind, base_url, max_tokens, temperature, idle_timeout_s) = match &provider {
        Some(p) => (
            p.provider.clone(),
            p.base_url.clone(),
            p.max_tokens,
            p.temperature,
            p.idle_timeout_s,
        ),
        None => (
            model.provider.clone(),
            model.base_url.clone(),
            model.max_tokens,
            model.temperature,
            model.idle_timeout_s,
        ),
    };
    let api_key = if kind == "ollama" {
        None
    } else if let Some(p) = &provider {
        state
            .creds
            .get(&crate::state::provider_credential_key(&p.id))
            .map_err(|e| e.to_string())?
    } else {
        state
            .creds
            .get(&credential_key(&model.id))
            .map_err(|e| e.to_string())?
    };
    // 会话头：显式开关或地址识别（旧配置没有开关，靠地址自动生效）。
    let provider_key = provider.as_ref().map(|p| p.id.clone()).unwrap_or_else(|| model.id.clone());
    let session_header =
        provider.as_ref().map(|p| p.session_header).unwrap_or(false)
            || ai::provider::is_opencode_base(&base_url);
    let session_id = session_header.then(|| client_session_id(state, &provider_key, &active_doc_key(state)));
    Ok(ai::Resolved {
        provider: kind.clone(),
        base_url,
        model: model.model.clone(),
        api_key,
        max_tokens,
        temperature: Some(temperature),
        idle_timeout: ai::provider::idle_timeout_for(&kind, idle_timeout_s),
        session_header,
        session_id,
        extra_headers: Vec::new(),
    })
}

/// 会话过期类错误统一收尾：广播 `cloud://changed`，让侧栏**立刻**回到未登录 ——
/// 别再出现"侧栏登录着、AI 一调就报 token 过期"的假象（2026-10-16 用户反馈）。
/// 错误本身继续由调用方上抛。
fn note_session_error(app: &AppHandle, err: &str) {
    if err.contains(crate::cloud::ERR_SESSION_EXPIRED) {
        let _ = app.emit(events::CLOUD_CHANGED, ());
    }
}

/// 错误文案：OpenCode 一类上游的 400 会只回一段 JSON；补一句"该怎么做"。
fn ai_error_text(err: &ai::ChatError) -> String {
    let text = err.to_string();
    if text.contains("MissingSessionID") {
        format!(
            "{text}\n提示：该上游要求 x-opencode-session。请在供应商设置里勾选「发送会话头」，或改用云网关。"
        )
    } else if let Some(n) = ai::max_tokens_ceiling(err) {
        // 走到这里说明那次自愈重试也没过（或报文里没有可解析的范围）。
        format!(
            "{text}\n提示：该模型允许的 max_tokens 上限是 {n}。把这个供应商的「最大 Tokens」改成 ≤ {n}，或留空交给上游默认。"
        )
    } else {
        text
    }
}

/// 正文与思考走两条事件：界面在"还没有正文"时要能显示思考进度（见 Chunk 的说明）。
/// 收成一个函数：401 续期重试需要**第二个**转发闭包（FnMut 不可克隆）。
fn delta_forwarder(app: tauri::AppHandle, request_id: String) -> impl FnMut(ai::Chunk) {
    move |chunk: ai::Chunk| match chunk {
        ai::Chunk::Text(piece) => {
            let _ = app.emit(
                events::AI_DELTA,
                AiDelta { request_id: request_id.clone(), delta: piece },
            );
        }
        ai::Chunk::Reasoning(piece) => {
            let _ = app.emit(
                events::AI_THINKING,
                AiThinking { request_id: request_id.clone(), delta: piece },
            );
        }
    }
}

/// 给网关请求补归因头。BYOK 一律不加：这些是服务端内部账本元数据，不该送给第三方上游。
fn with_attribution(mut r: ai::Resolved, req: &AiChatRequest, gateway: bool) -> ai::Resolved {
    if !gateway {
        return r;
    }
    let push = |r: &mut ai::Resolved, name: &str, value: Option<&str>| {
        if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
            r.extra_headers.push((name.to_string(), v.to_string()));
        }
    };
    push(&mut r, "X-Diagramon-Scene", req.scene.as_deref());
    push(&mut r, "X-Diagramon-Retry-Of", req.retry_of.as_deref());
    r
}

/// 识图最多两张：新数组优先，旧单图字段作为兼容补进来；去掉重复值与空串。
fn request_images(req: &AiChatRequest) -> Vec<String> {
    let mut out: Vec<String> = req
        .image_data_urls
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(one) = req.image_data_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !out.iter().any(|s| s == one) {
            out.insert(0, one.to_string());
        }
    }
    out.truncate(2);
    out
}

/// 发起一次流式对话：立刻返回，内容经 `ai://delta` / `ai://done` / `ai://failed` 推进来。
#[tauri::command]
pub async fn ai_chat(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: AiChatRequest,
) -> R<bool> {
    let st = state.inner().clone();
    // 只有网关模型发归因头；BYOK 的 401 是用户自己的密钥坏了，重试没有意义
    let gateway = req.model_id.starts_with(app_ipc::GATEWAY_MODEL_PREFIX);
    let mut resolved = match resolve_target(&st, &req.model_id).await {
        Ok(r) => r,
        Err(e) => {
            note_session_error(&app, &e);
            return Err(e);
        }
    };
    resolved = with_attribution(resolved, &req, gateway);

    let out_format = req.output_format.unwrap_or(req.format);
    let messages = ai::build_messages_with_history_images(
        out_format,
        req.intent,
        &req.prompt,
        req.context.as_deref(),
        &request_images(&req),
        &req.history,
        &req.files,
    );
    // 长期记忆：并进**第一条 system 消息**的正文（严格网关只允许一条 system，见 inject_memory）。
    // 关掉开关时这里拿到 `None`，请求体与没有记忆时**逐字节一致**。
    let messages = match memory_block(&st, &active_doc_key(&st)) {
        Some(block) => ai::inject_memory(messages, &block),
        None => messages,
    };
    // 配色约定紧挨着用户内容（记忆在前、规范在后）：模型最容易遵守"离得最近"的硬约束。
    let messages = match palette_block(&st, out_format) {
        Some(block) => ai::inject_memory(messages, &block),
        None => messages,
    };

    let request_id = req.request_id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    st.cancels().insert(request_id.clone(), cancel.clone());

    let used_model = resolved.model.clone();
    // 只有网关模型做 401 续期重试：BYOK 的 401 是用户自己的密钥坏了，重试没有意义
    let gateway = req.model_id.starts_with(app_ipc::GATEWAY_MODEL_PREFIX);
    let model_id = req.model_id.clone();
    let attribution = req.clone();
    tauri::async_runtime::spawn(async move {
        let on_delta = delta_forwarder(app.clone(), request_id.clone());

        // 空闲档决定用哪个客户端实例（reqwest 的 read_timeout 只能在 ClientBuilder 上设）；
        // 云网关解析出的就是默认档，取回的是同一个默认池。
        let http = st.http_for_idle(resolved.idle_timeout);
        // 自愈会换掉 `max_tokens`，之后的每次重发都用换过的那份
        let mut resolved = resolved;
        // messages 先 clone 进第一次调用：401 重试要用原来的再发一遍
        let mut result =
            ai::stream_chat(&http, &resolved, messages.clone(), &cancel, on_delta).await;

        // `max_tokens` 超限自愈：严格型上游（DeepSeek 官方 / opencode Go …）对超限是
        // **直接 400 拒掉整轮**，报文里带着它自己的上限。400 一定发生在读到任何增量之前，
        // 所以用那个上限重发一次是零计费风险的 —— 用户不必去设置里猜一个能过的数。
        // 只重试一次、**不回写 settings**（那个值整个供应商共用，回写会把一个模型的上限
        // 变成全家的上限），再错就把原样错误交给界面。
        if let Err(e) = &result {
            if let Some(fixed) = ai::with_max_tokens_ceiling(&resolved, e) {
                resolved = fixed;
                let on_delta_heal = delta_forwarder(app.clone(), request_id.clone());
                result =
                    ai::stream_chat(&http, &resolved, messages.clone(), &cancel, on_delta_heal)
                        .await;
            }
        }

        // 网络类失败（请求没送达 / 一帧未到就断）**自动重试一次**。走到 `Network` 就
        // 意味着用户一个字都没收到 —— 收到正文后断流会原样交付（Ok），收到思考后断流
        // 是 `Interrupted`（上游已计费，重试是用户的决定）—— 都不会进到这里，所以
        // 这里重试不会让用户看到重复内容，上游大概率也还没产出，计费风险可接受。
        // （真机实录 2026-10-16：改图流中途连接静默断死，报 "error decoding response
        // body"，用户只能手动重发。）
        if matches!(result, Err(ai::ChatError::Network(_))) && !cancel.load(Ordering::Relaxed) {
            let on_delta_retry = delta_forwarder(app.clone(), request_id.clone());
            result =
                ai::stream_chat(&http, &resolved, messages.clone(), &cancel, on_delta_retry)
                    .await;
        }

        // 网关 401 = access token 在服务端被拒（本地看还没过期/时钟不同步都可能）：
        // 续期一次再试一轮 —— 此时尚未向前端输出任何内容，重试是安全的。
        if gateway {
            if let Err(ai::ChatError::Http { status: 401, .. }) = &result {
                match crate::cloud::refresh_tokens(&st).await {
                    Ok(_) => {
                        if let Ok(mut resolved2) = resolve_target(&st, &model_id).await {
                            resolved2 = with_attribution(resolved2, &attribution, true);
                            let on_delta2 = delta_forwarder(app.clone(), request_id.clone());
                            let http2 = st.http_for_idle(resolved2.idle_timeout);
                            result = ai::stream_chat(&http2, &resolved2, messages, &cancel, on_delta2).await;
                        }
                    }
                    Err(e) if !crate::cloud::is_network_failure(&e) => {
                        // 续期被服务端拒绝 = 会话真的死了：清凭据 + 广播，界面立刻回未登录
                        crate::cloud::clear_session(&st);
                        let _ = app.emit(events::CLOUD_CHANGED, ());
                        result = Err(ai::ChatError::Session(crate::cloud::ERR_SESSION_EXPIRED.into()));
                    }
                    Err(_) => {}
                }
            }
        }

        match result {
            Ok((text, _reasoning, usage)) => {
                let _ = app.emit(
                    events::AI_DONE,
                    AiDone {
                        request_id: request_id.clone(),
                        text,
                        model: used_model,
                        prompt_tokens: usage.prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        reasoning_tokens: usage.reasoning_tokens,
                        usage_source: if usage.reported() { "server" } else { "none" }.to_string(),
                        // 流是怎么结束的：`length` = 被输出上限截断，`interrupted` = 中途断流。
                        // 前端据此把"半句话"说清楚（以前这两个状态在界面上看不见）。
                        finish: usage.finish.as_str().to_string(),
                        ledger_id: usage.ledger_id.clone(),
                    },
                );
            }
            Err(ai::ChatError::Cancelled) => {
                let _ = app.emit(
                    events::AI_FAILED,
                    AiFailed { request_id: request_id.clone(), message: "已取消".into() },
                );
            }
            Err(e) => {
                let _ = app.emit(
                    events::AI_FAILED,
                    AiFailed { request_id: request_id.clone(), message: ai_error_text(&e) },
                );
            }
        }
        st.cancels().remove(&request_id);
    });

    // **不能返回 `Ok(())`**：`async` 命令返回 `Result<(), String>` 时，
    // 响应会被 WebView2/wry 静默丢掉，前端 `await` 永远不结算（真机实测）。
    // `sync` + `()` 没问题（doc_set_caret / cred_set），所以规矩是：
    // **async 命令一律返回有意义的值**。
    Ok(true)
}

/* ---------------- AI 受控工具循环 ---------------- */

/// 把工具结果截成"给界面看的一行"：换行折叠、超长截断。
/// 回给模型的**完整**结果已经在对话里，这里只是活动播报，别把整个工具输出又塞回前端。
fn step_summary(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(160).collect();
    if flat.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// 包装一层工具：每次执行都向界面播报 `ai://agent`。
///
/// 包在**工具**上而不是给循环加回调，是有意的 —— `ai::agent::run` 的签名保持不变
/// （方案红线：`crates/ai` 只做加法），而工具执行本来就是"活动发生"的确切时刻。
struct ReportingTool {
    inner: Box<dyn ai::Tool>,
    app: AppHandle,
    request_id: String,
    step: Arc<AtomicU32>,
}

impl ai::Tool for ReportingTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn schema(&self) -> serde_json::Value {
        self.inner.schema()
    }

    fn call(&self, args: &serde_json::Value) -> Result<String, String> {
        let n = self.step.fetch_add(1, Ordering::Relaxed) + 1;
        let result = self.inner.call(args);
        let (ok, summary) = match &result {
            Ok(text) => (true, step_summary(text)),
            Err(e) => (false, step_summary(e)),
        };
        let _ = self.app.emit(
            events::AI_AGENT,
            AiAgentStep {
                request_id: self.request_id.clone(),
                step: n,
                tool: self.inner.name().to_string(),
                summary,
                ok,
            },
        );
        result
    }
}

/// 受控工具循环：请求体与 `ai_chat` 完全相同（`AiChatRequest`），模型侧换成
/// **非流式多步**（`ai::agent::run`），每步工具活动经 `ai://agent` 播报，
/// 收尾与 `ai_chat` 一致（`ai://done` / `ai://failed`）。
///
/// 工具只作用于**当前活动文档**的内存模型（`ai_tools::build`）——
/// 与记忆的作用域同一来源（`session.active`），不新增请求字段。
#[tauri::command]
pub async fn ai_agent_run(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: AiChatRequest,
) -> R<bool> {
    let st = state.inner().clone();
    let gateway = req.model_id.starts_with(app_ipc::GATEWAY_MODEL_PREFIX);
    let mut resolved = match resolve_target(&st, &req.model_id).await {
        Ok(r) => r,
        Err(e) => {
            note_session_error(&app, &e);
            return Err(e);
        }
    };
    resolved = with_attribution(resolved, &req, gateway);

    // 工具作用的对象是**当前活动文档**，与记忆的作用域同一来源（`session.payload().active`）
    let doc_id = st.session().payload().active.unwrap_or_default();
    let tools = crate::ai_tools::build(st.clone(), doc_id);

    let out_format = req.output_format.unwrap_or(req.format);
    let messages = ai::build_messages_with_history_images(
        out_format,
        req.intent,
        &req.prompt,
        req.context.as_deref(),
        &request_images(&req),
        &req.history,
        &req.files,
    );
    // 长期记忆与 `ai_chat` 同一套注入（关掉时逐字节一致）
    let messages = match memory_block(&st, &active_doc_key(&st)) {
        Some(block) => ai::inject_memory(messages, &block),
        None => messages,
    };
    // 配色约定紧挨着用户内容（记忆在前、规范在后）：模型最容易遵守"离得最近"的硬约束。
    let messages = match palette_block(&st, out_format) {
        Some(block) => ai::inject_memory(messages, &block),
        None => messages,
    };

    let request_id = req.request_id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    st.cancels().insert(request_id.clone(), cancel.clone());

    let used_model = resolved.model.clone();
    tauri::async_runtime::spawn(async move {
        let http = st.http_for_idle(resolved.idle_timeout);
        let completer = ai::HttpCompleter { client: &http, resolved: &resolved };
        let step = Arc::new(AtomicU32::new(0));
        let wrapped: Vec<Box<dyn ai::Tool>> = tools
            .into_iter()
            .map(|t| {
                Box::new(ReportingTool {
                    inner: t,
                    app: app.clone(),
                    request_id: request_id.clone(),
                    step: step.clone(),
                }) as Box<dyn ai::Tool>
            })
            .collect();

        let result = ai::run(&completer, messages, &wrapped, ai::DEFAULT_MAX_STEPS, &cancel).await;

        match result {
            Ok(outcome) => {
                let _ = app.emit(
                    events::AI_DONE,
                    AiDone {
                        request_id: request_id.clone(),
                        text: outcome.text,
                        model: used_model,
                        prompt_tokens: None,
                        completion_tokens: None,
                        reasoning_tokens: None,
                        usage_source: "none".to_string(),
                        // 工具循环是**非流式多步**，没有"流结束"这回事：终态留给上游解析，
                        // 这里如实报"这条路不给终态"（界面只对已知值动作，见 `AiDone.finish`）。
                        finish: String::new(),
                        ledger_id: None,
                    },
                );
            }
            Err(ai::ChatError::Cancelled) => {
                let _ = app.emit(
                    events::AI_FAILED,
                    AiFailed { request_id: request_id.clone(), message: "已取消".into() },
                );
            }
            Err(e) => {
                let _ = app.emit(
                    events::AI_FAILED,
                    AiFailed { request_id: request_id.clone(), message: ai_error_text(&e) },
                );
            }
        }
        st.cancels().remove(&request_id);
    });

    // 与 `ai_chat` 同一条真机教训：async 命令返回 `Result<(), _>` 会被 wry 静默吞掉
    Ok(true)
}

#[tauri::command]
pub fn ai_cancel(state: State<'_, Arc<AppState>>, id: String) -> R<()> {
    match state.cancels().get(&id) {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }
        None => Err("这个请求已经结束了".into()),
    }
}

/// 官方 SystemOne：服务端代理，客户端不持有 Console Key。
///
/// 走云网关的 `authed_send`，401 会自动续期一次；任何失败都只影响意图判定。
async fn official_intent(
    st: &AppState,
    req: &IntentClassifyRequest,
    prefs: &app_ipc::IntentPrefs,
) -> Result<IntentClassifyResult, String> {
    let body = serde_json::json!({
        "prompt": req.prompt,
        "has_document": req.has_document,
        "has_selection": req.has_selection,
        "has_image": req.has_image,
        "has_text_files": req.has_text_files,
        "current_intent": ai::decision::intent_name(req.current_intent),
        "document_head": req.document_head,
    });
    let v = crate::cloud::call_json(
        st,
        reqwest::Method::POST,
        "/ai/systemone",
        Some(body),
        true,
    )
    .await?;
    let intent = v
        .get("intent")
        .and_then(|x| x.as_str())
        .and_then(ai::decision::parse_intent)
        .ok_or_else(|| "official:bad_intent".to_string())?;
    let confidence = v.get("confidence").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
    let probabilities: std::collections::BTreeMap<String, f32> = v
        .get("probabilities")
        .cloned()
        .and_then(|x| serde_json::from_value(x).ok())
        .unwrap_or_default();
    let fallback = v.get("fallback").and_then(|x| x.as_bool()).unwrap_or(false);
    let mut reason = v
        .get("reason")
        .and_then(|x| x.as_str())
        .map(str::to_string);
    if !fallback && intent == AiIntent::Vision {
        // 识图只由图片附件硬规则决定；服务端返回 vision 视为无效。
        return Ok(IntentClassifyResult {
            intent: req.current_intent,
            confidence,
            probabilities,
            model: prefs.model.clone(),
            elapsed_ms: 0,
            fallback: true,
            reason: Some("invalid:vision".into()),
        });
    }
    let mut fallback = fallback;
    if !fallback && confidence < prefs.min_confidence {
        fallback = true;
        reason = Some("low-confidence".into());
    }
    if !fallback && confidence < prefs.high_confidence {
        reason = Some("medium-confidence".into());
    }
    Ok(IntentClassifyResult {
        intent: if fallback { req.current_intent } else { intent },
        confidence,
        probabilities,
        model: v
            .get("model")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| prefs.model.clone()),
        elapsed_ms: v.get("elapsed_ms").and_then(|x| x.as_u64()).unwrap_or(0),
        fallback,
        reason,
    })
}

/// 意图判定：硬规则 → 官方/自定义 SystemOne → 回退。
///
/// **永远不会因为判定失败而让发送失败**：上游超时/未登录/未配置/低置信都只返回
/// `fallback=true`，由 UI 保持滑块当前值。真正的发送由 `ai_chat` 负责。
#[tauri::command]
pub async fn ai_resolve_intent(
    state: State<'_, Arc<AppState>>,
    req: IntentClassifyRequest,
) -> R<IntentClassifyResult> {
    let st = state.inner().clone();
    let started = std::time::Instant::now();

    let done = |intent: AiIntent, confidence: f32, fallback: bool, reason: &str| IntentClassifyResult {
        intent,
        confidence,
        probabilities: std::collections::BTreeMap::new(),
        model: String::new(),
        elapsed_ms: ai::decision::elapsed_ms(started),
        fallback,
        reason: Some(reason.to_string()),
    };

    if let Some(it) = req.override_intent {
        return Ok(done(it, 1.0, false, "override"));
    }
    if req.has_image {
        return Ok(done(AiIntent::Vision, 1.0, true, "hard:image"));
    }
    if !req.has_document {
        return Ok(done(AiIntent::Generate, 1.0, true, "hard:no-document"));
    }

    let prefs = st.settings().ai.intent.clone();
    let mode = if prefs.mode.trim().is_empty() {
        // 旧设置没有 mode：开过旧开关的继续走自定义；没开过的采用新的默认官方。
        if prefs.enabled { "custom" } else { "auto" }
    } else {
        prefs.mode.trim()
    };
    if mode == "off" {
        return Ok(done(req.current_intent, 0.0, true, "disabled"));
    }
    if mode == "official" || mode == "auto" {
        return match official_intent(&st, &req, &prefs).await {
            Ok(r) => Ok(r),
            Err(e) => Ok(done(req.current_intent, 0.0, true, &format!("official:{e}"))),
        };
    }
    if mode != "custom" {
        return Ok(done(req.current_intent, 0.0, true, "disabled"));
    }

    let key = match st
        .creds
        .get(&crate::state::provider_credential_key("intent-classifier"))
    {
        Ok(Some(k)) if !k.trim().is_empty() => k,
        _ => return Ok(done(req.current_intent, 0.0, true, "not-configured")),
    };

    let timeout = std::time::Duration::from_millis(prefs.timeout_ms.clamp(300, 15000) as u64);
    let http = st.http_for_idle(timeout);
    let input = ai::decision::DecisionInput {
        prompt: &req.prompt,
        has_document: req.has_document,
        has_selection: req.has_selection,
        has_image: req.has_image,
        has_text_files: req.has_text_files,
        current_intent: req.current_intent,
        document_head: req.document_head.as_deref(),
    };
    let client = ai::decision::DecisionClient {
        client: &http,
        base_url: prefs.base_url.trim(),
        api_key: key.trim(),
        model: prefs.model.trim(),
        timeout,
    };

    match client.classify(&input).await {
        Ok(d) => {
            if d.intent == AiIntent::Vision {
                return Ok(done(req.current_intent, d.confidence, true, "invalid:vision"));
            }
            if d.confidence < prefs.min_confidence {
                return Ok(done(req.current_intent, d.confidence, true, "low-confidence"));
            }
            Ok(IntentClassifyResult {
                intent: d.intent,
                confidence: d.confidence,
                probabilities: d.probabilities,
                model: if d.model.is_empty() {
                    prefs.model.clone()
                } else {
                    d.model
                },
                elapsed_ms: ai::decision::elapsed_ms(started),
                fallback: false,
                reason: if d.confidence < prefs.high_confidence {
                    Some("medium-confidence".to_string())
                } else {
                    None
                },
            })
        }
        Err(e) => Ok(done(
            req.current_intent,
            0.0,
            true,
            &format!("upstream:{e}"),
        )),
    }
}

/* ---------------- AI 会话持久化 ---------------- */

/// 把文档解析成"会话身份"：`(key, path)`。
///
/// 身份有两种（3.8.0 起）：
///
/// * 文档有路径 → `doc_key(path)`（路径 SHA256）—— 路径才是跨会话稳定的东西；
/// * 文档还没保存 → `draft-<doc.id>` —— 未保存文档本来就在草稿仓（`recovery/`）里，
///   重启时 `adopt_draft` **保留原 id**，所以草稿会话重启后仍指得回同一份文档。
///   这是"从无到有生成图"的对话不再丢的关键：以前这类文档返回 `None`，
///   `conversation_save` 直接回 `false`，整段对话从未落盘。
///
/// 路径返回空串表示草稿（写进会话的 `path` 字段，仅供人工排查）。
fn conversation_key(state: &AppState, doc_id: &str) -> R<(String, String)> {
    let s = state.session();
    let d = s.get(doc_id).ok_or_else(|| format!("文档不存在：{doc_id}"))?;
    Ok((
        app_core::conversations::key_for(d.path.as_deref(), doc_id),
        d.path.clone().unwrap_or_default(),
    ))
}

/* ---------------- 对话历史（全部会话） ---------------- */

/// 当前会话里还开着的无路径文档键（`draft-<id>`）。
///
/// 自动保存关闭时它们没有草稿文件，但对「对话历史」来说仍然是活着的文档，
/// 不能显示成「已失联」，更不该被清理掉。
fn live_draft_keys(state: &AppState) -> Vec<String> {
    let s = state.session();
    s.payload()
        .docs
        .iter()
        .filter(|d| d.path.as_deref().map_or(true, |p| p.trim().is_empty()))
        .map(|d| app_core::conversations::draft_key(&d.id))
        .collect()
}

/// 「对话历史 → 全部」：读出全部会话的元数据（按更新时间倒序，最多 `MAX_LIST` 条）。
///
/// 只读 meta（`<key>.meta.json`），**不解析会话全文**（思考原文落盘后单份可能上百 KB）。
/// 旧会话没有 meta 时就地补写一次（见 `conversations::list`）。
#[tauri::command]
pub fn conversation_list(state: State<'_, Arc<AppState>>) -> R<Vec<ConvMeta>> {
    let live = live_draft_keys(state.inner());
    Ok(app_core::conversations::list_with_live(
        &state.paths.conversations_dir(),
        &state.recovery_dir,
        &live,
    ))
}

/// 按**会话键**读回全文（列表的「导出 Markdown」用；`conversation_load` 是按文档 id 取）。
#[tauri::command]
pub fn conversation_read(state: State<'_, Arc<AppState>>, key: String) -> R<Conversation> {
    Ok(app_core::conversations::load(&state.paths.conversations_dir(), &key))
}

/// 删掉一段会话（含 meta）。只动本机这一份，**不动用户的文件**。
#[tauri::command]
pub fn conversation_delete(state: State<'_, Arc<AppState>>, key: String) -> R<bool> {
    app_core::conversations::clear(&state.paths.conversations_dir(), &key)?;
    Ok(true)
}

/// 打开 / 恢复一段会话对应的文档（「对话历史 → 全部」的主动作）。
///
/// 三种归属三种做法（《AI会话找回方案》§4.4）：
/// * **文档**（路径还在）→ 打开那个文件；已开着就切过去；
/// * **草稿**（还没保存、草稿仓里还活着）→ 就是那个未保存的标签页，激活它；
/// * **已失联**（文件没了 / 草稿也关了）→ **恢复成一张新标签页**：新建同格式文档，把会话
///   搬到新身份下。恢复只带对话与生成的代码 —— 原文件里的手工改动回不来，界面要讲清楚。
#[tauri::command]
pub fn conversation_open(state: State<'_, Arc<AppState>>, key: String) -> R<Doc> {
    let dir = state.paths.conversations_dir();
    let meta = app_core::conversations::list(&dir, &state.recovery_dir)
        .into_iter()
        .find(|m| m.key == key)
        .ok_or_else(|| format!("找不到这段会话：{key}"))?;

    // ① 文档：打开磁盘上的那份（与 `doc_open_paths` 共用收尾：恢复渲染选项 + 最近打开）
    if !meta.path.is_empty() && !meta.missing {
        let (opened, failed) = state.session().open_paths(&[meta.path.clone()]);
        let Some(id) = opened.first().cloned() else {
            return Err(failed
                .first()
                .map(|(_, e)| e.clone())
                .unwrap_or_else(|| "打开失败".to_string()));
        };
        after_open_file(state.inner(), &id);
        return state.session().get(&id).cloned().ok_or_else(|| format!("文档不存在：{id}"));
    }

    // ② 草稿还活着：会话里还开着这份未保存文档就是它。
    //    不能只看 `meta.live_draft`（= 草稿仓里有文件）—— 自动保存关闭时没有草稿文件，
    //    但标签页仍然是活着的；直接按 `draft-<id>` 回会话里找。
    if meta.path.is_empty() {
        if let Some(id) = key.strip_prefix("draft-") {
            if state.session().activate(id) {
                return state.session().get(id).cloned().ok_or_else(|| format!("文档不存在：{id}"));
            }
        }
    }

    // ③ 已失联：新开一张同格式标签页，把会话搬过去，并**把最后生成的那张图放回正文**。
    //    只搬对话等于恢复出一个见面示例图 —— "会话在、图没了"，这个恢复就没意义。
    //    代码取自会话里最后一个匹配格式的 ``` 围栏；手工改动本来就不在会话里（界面文案已写明）。
    let conv = app_core::conversations::load(&dir, &key);
    let restored = app_core::conversations::last_generated_code(&conv.turns, &meta.format);
    let fmt = FormatId::from_str_opt(&meta.format)
        .or_else(|| restored.as_ref().map(|(f, _)| *f))
        .unwrap_or(FormatId::Mermaid);
    let doc = state.session().new_doc(fmt);
    if let Some((_, code)) = restored {
        state.session().set_body(&doc.id, code);
    }
    let to = app_core::conversations::key_for(None, &doc.id);
    app_core::conversations::migrate(&dir, &key, &to, None)?;
    state.session()
        .get(&doc.id)
        .cloned()
        .ok_or_else(|| format!("文档不存在：{}", doc.id))
}

/// 清理 N 天前的**已失联**会话（「对话历史 → 全部」顶栏那个动作）。
///
/// 只清孤儿：文件还在的文档会话、草稿仓里还活着的草稿会话**永远不动** ——
/// 会话删了就回不来，误删比留着更糟。返回清掉的条数。
#[tauri::command]
pub fn conversation_prune(state: State<'_, Arc<AppState>>, days: u32) -> R<u32> {
    let dir = state.paths.conversations_dir();
    let cutoff = now_ms() - (days.max(1) as i64) * 86_400_000;
    let live = live_draft_keys(state.inner());
    let mut n = 0u32;
    for m in app_core::conversations::list_with_live(&dir, &state.recovery_dir, &live) {
        let orphan = (!m.path.is_empty() && m.missing) || (m.path.is_empty() && !m.live_draft);
        if orphan && m.updated_at < cutoff {
            app_core::conversations::clear(&dir, &m.key)?;
            n += 1;
        }
    }
    Ok(n)
}

/// 读该文档的会话。没存过 → 空会话。
#[tauri::command]
pub fn conversation_load(state: State<'_, Arc<AppState>>, id: String) -> R<Conversation> {
    let (key, _path) = conversation_key(&state, &id)?;
    Ok(app_core::conversations::load(&state.paths.conversations_dir(), &key))
}

/// 存该文档的会话。返回 `false` = **真写盘失败**（此时界面要提示一次）；
/// 未保存文档走草稿身份，照样落盘并返回 `true`。
#[tauri::command]
pub fn conversation_save(
    state: State<'_, Arc<AppState>>,
    id: String,
    turns: Vec<ConversationTurn>,
) -> R<bool> {
    let (key, path) = conversation_key(&state, &id)?;
    let (name, format) = {
        let s = state.session();
        let d = s.get(&id).ok_or_else(|| format!("文档不存在：{id}"))?;
        (d.name.clone(), d.format.as_str().to_string())
    };
    let conv = Conversation { doc_key: key, path, turns, updated_at: now_ms() };
    app_core::conversations::save_doc(
        &state.paths.conversations_dir(),
        &conv,
        &name,
        &format,
    )?;
    Ok(true)
}

/// 清该文档的会话（含 meta）。
#[tauri::command]
pub fn conversation_clear(state: State<'_, Arc<AppState>>, id: String) -> R<bool> {
    let (key, _path) = conversation_key(&state, &id)?;
    app_core::conversations::clear(&state.paths.conversations_dir(), &key)?;
    Ok(true)
}

/* ---------------- AI 长期记忆 ---------------- */

/// 某个文档的稳定身份（不存在 / 未保存 ⇒ 空串）。
fn doc_key_of(state: &AppState, doc_id: &str) -> String {
    if doc_id.is_empty() {
        return String::new();
    }
    let s = state.session();
    s.get(doc_id)
        .and_then(|d| d.path.clone())
        .map(|p| app_core::conversations::doc_key(&p))
        .unwrap_or_default()
}

/// **当前活动文档**的稳定身份。记忆的作用域判定要用它 ——
/// AI 面板永远是"针对当前这份文档"的，请求体里也就没有必要再带一次 doc id。
///
/// 走 `payload().active` 而不是读 `Session` 的字段：`active` 是私有的，
/// 且 `payload()` 本来就是"对外可读的那一份"（契约在 `app-ipc`）。
fn active_doc_key(state: &AppState) -> String {
    let s = state.session();
    let payload = s.payload();
    payload
        .active
        .as_deref()
        .and_then(|id| s.get(id))
        .and_then(|d| d.path.clone())
        .map(|p| app_core::conversations::doc_key(&p))
        .unwrap_or_default()
}

/// 组装要注入的记忆块。**开关关掉 ⇒ `None`**，请求体于是与没有记忆时完全一致。
fn memory_block(state: &AppState, doc_key: &str) -> Option<String> {
    if !state.settings().ai.memory_enabled {
        return None;
    }
    let items = app_core::memory::load(&state.paths.memory_dir());
    let block = app_core::memory::prompt_block(&items, doc_key, app_core::memory::PROMPT_MAX_CHARS);
    if block.trim().is_empty() {
        None
    } else {
        Some(block)
    }
}

/// 当前活动文档实际生效的色系（文档级 > 设置默认；`""` = 关掉自动配色）。
fn active_scheme(state: &AppState) -> String {
    let s = state.session();
    let payload = s.payload();
    let doc = payload.active.as_deref().and_then(|id| s.get(id));
    match doc.and_then(|d| d.scheme.clone()) {
        Some(v) => v,
        None => state.settings().diagram_palette.clone(),
    }
}

/// 组装配色约定块。**色系为空 ⇒ `None`**：关掉自动配色时一个字节都不注入，
/// 否则模型会写出"没人兑现的角色标记"，用户看到的是"AI 说要配色、结果没色"。
///
/// 与记忆块同一套注入方式（并进第一条 system 消息的正文），
/// 不改 `system_prompt` 本身 —— 那个函数被 BYOK 与云网关共用。
fn palette_block(state: &AppState, format: FormatId) -> Option<String> {
    let rules = app_core::palette::prompt_rules(format)?;
    let id = active_scheme(state);
    if id.is_empty() {
        return None;
    }
    let name = app_core::palette::name_zh(&id)?;
    Some(format!(
        "自动配色（必须遵守）：当前色系「{name}」。色值由应用按色系落地，你只标角色。\n{rules}"
    ))
}

fn memory_list(state: &AppState, doc_id: &str) -> MemoryList {
    MemoryList {
        items: app_core::memory::load(&state.paths.memory_dir()),
        doc: doc_key_of(state, doc_id),
    }
}

#[tauri::command]
pub fn ai_memory_list(state: State<'_, Arc<AppState>>, id: String) -> R<MemoryList> {
    Ok(memory_list(&state, &id))
}

/// 新增或更新一条（同 id 即更新）。**内容为空 / 已达条数上限** ⇒ 明确报错，不静默吞掉。
#[tauri::command]
pub fn ai_memory_save(
    state: State<'_, Arc<AppState>>,
    id: String,
    entry: MemoryEntry,
) -> R<MemoryList> {
    let dir = state.paths.memory_dir();
    let mut items = app_core::memory::load(&dir);
    if !app_core::memory::upsert(&mut items, entry) {
        return Err("这条记忆是空的，或已经达到条数上限".into());
    }
    app_core::memory::save(&dir, &items)?;
    Ok(memory_list(&state, &id))
}

#[tauri::command]
pub fn ai_memory_delete(
    state: State<'_, Arc<AppState>>,
    id: String,
    entry: String,
) -> R<MemoryList> {
    let dir = state.paths.memory_dir();
    let mut items = app_core::memory::load(&dir);
    items.retain(|e| e.id != entry);
    app_core::memory::save(&dir, &items)?;
    Ok(memory_list(&state, &id))
}

/// 清空。`kind == "pending"` 只清"待确认"的候选（用户想扔掉模型猜的那些但保留自己写的）。
#[tauri::command]
pub fn ai_memory_clear(state: State<'_, Arc<AppState>>, id: String, kind: String) -> R<MemoryList> {
    let dir = state.paths.memory_dir();
    let mut items = app_core::memory::load(&dir);
    if kind == "pending" {
        items.retain(|e| e.state != MemoryState::Pending);
    } else {
        items.clear();
    }
    app_core::memory::save(&dir, &items)?;
    Ok(memory_list(&state, &id))
}

/// 一轮对话结束后让模型总结候选记忆，写成 `Pending`（**不注入**，等用户确认）。
///
/// 这是**额外一次真实调用**，所以两道开关都要放行才发：`memory_enabled` ∧ `memory_auto`。
/// 拿不到候选、解析失败、上游报错 —— 一律**静默返回当前清单**：记忆是锦上添花，
/// 它失败了不该在界面上报一次错（那会让用户以为对话本身出了问题）。
#[tauri::command]
pub async fn ai_memory_extract(
    state: State<'_, Arc<AppState>>,
    id: String,
    model_id: String,
    prompt: String,
    reply: String,
) -> R<MemoryList> {
    let st = state.inner().clone();
    let (enabled, auto) = {
        let s = st.settings();
        (s.ai.memory_enabled, s.ai.memory_auto)
    };
    if !enabled || !auto || prompt.trim().is_empty() || reply.trim().is_empty() {
        return Ok(memory_list(&st, &id));
    }

    let dir = st.paths.memory_dir();
    let mut items = app_core::memory::load(&dir);
    if items.len() >= app_core::memory::MAX_ENTRIES {
        return Ok(memory_list(&st, &id));
    }

    let resolved = resolve_target(&st, &model_id).await?;
    let messages = vec![
        serde_json::json!({ "role": "system", "content": ai::MEMORY_EXTRACT_SYSTEM }),
        serde_json::json!({ "role": "user", "content": ai::memory_extract_user(&prompt, &reply) }),
    ];
    // 与对话那条路同一套自愈：记忆提取是**静默**的（失败一律不打扰用户），
    // 但一条超限的 `max_tokens` 会让它每次都白跑一次真实调用。
    let client = st.http_for_idle(resolved.idle_timeout);
    let mut attempt = ai::chat_once(&client, &resolved, messages.clone()).await;
    if let Err(e) = &attempt {
        if let Some(fixed) = ai::with_max_tokens_ceiling(&resolved, e) {
            attempt = ai::chat_once(&client, &fixed, messages).await;
        }
    }
    let Ok((text, _usage)) = attempt else {
        return Ok(memory_list(&st, &id));
    };

    let now = now_ms();
    let mut added = false;
    for (i, text) in ai::parse_memory_candidates(&text).into_iter().enumerate() {
        // 清单里已有的（不论状态）不再重复收 —— 否则同一句偏好会一轮攒一条
        if items.iter().any(|e| e.text.trim().eq_ignore_ascii_case(text.trim())) {
            continue;
        }
        let entry = MemoryEntry {
            id: format!("mem-{now}-{i}"),
            text,
            // 自动候选默认**全局**：偏好多半跨文档成立；用户确认时可以改成"本文档"
            scope: MemoryScope::Global,
            doc: String::new(),
            state: MemoryState::Pending,
            source: "auto".into(),
            enabled: true,
            at: now + i as i64,
        };
        if app_core::memory::upsert(&mut items, entry) {
            added = true;
        }
    }
    if added {
        let _ = app_core::memory::save(&dir, &items);
    }
    Ok(memory_list(&st, &id))
}

#[cfg(test)]
mod resolve_tests {
    use super::*;
    use platform::{AppPaths, PlaintextStore};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// 最小 AppState：一个"地址就是 opencode.ai"的供应商 + 一个模型。
    ///
    /// 地址刻意用 opencode 那类，因为自锁的触发条件正是"按地址自动开会话头"
    /// （`ai::provider::is_opencode_base`）—— 别的上游走不到那条路。
    fn state_with_opencode_provider(base_url: &str) -> Arc<AppState> {
        let dir = std::env::temp_dir().join(format!("dgm-resolve-{}-{}", std::process::id(), base_url.len()));
        let paths = AppPaths { config_dir: dir.join("cfg"), data_dir: dir.join("data") };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let mut s = Settings::default();
        s.ai.providers.push(app_ipc::AiProvider {
            id: "p-open".into(),
            name: "opencode".into(),
            provider: "openai".into(),
            base_url: base_url.into(),
            max_tokens: None,
            temperature: 0.2,
            idle_timeout_s: None,
            session_header: false, // 靠地址识别，与真机那份设置一致
            has_key: true,
            key_hint: "oc_…".into(),
        });
        s.ai.models.push(AiModel {
            id: "p-open:m".into(),
            provider_id: "p-open".into(),
            model: "deepseek-v4.1-flash".into(),
            name: "deepseek-v4.1-flash".into(),
            provider: String::new(),
            base_url: String::new(),
            max_tokens: None,
            temperature: 0.2,
            idle_timeout_s: None,
            has_key: true,
            key_hint: "oc_…".into(),
        });
        app_core::settings::save(&paths.settings_file(), &s).unwrap();
        let creds = Arc::new(PlaintextStore::new(paths.credentials_dir()));
        Arc::new(AppState::new(paths, creds))
    }

    /// 回归（真机 2026-10-21）：`session_header == true` 时 `resolve_target` **自己把自己
    /// 锁死** —— settings 的 guard 活到函数末尾，而 `client_session_id` 又去 `state.settings()`
    /// （`std::sync::Mutex` 不可重入 ⇒ 同线程二次加锁永久阻塞）。后果不是"这一次请求失败"，
    /// 而是：AI 面板永远停在"正在等待模型…"、前端 `await invoke("ai_chat")` 永不结算、
    /// 并且**之后所有 `settings_*` 命令（连设置窗口）一起挂死**。
    ///
    /// 自锁的线程拉不回来，所以这里只能用超时断言，不能 join。
    #[test]
    fn resolve_target_with_a_session_header_provider_does_not_self_deadlock() {
        let st = state_with_opencode_provider("https://opencode.ai/zen/go/v1");
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let got = tauri::async_runtime::block_on(resolve_target(&st, "p-open:m"))
                .map(|r| (r.session_header, r.session_id.is_some(), r.base_url, r.max_tokens));
            let _ = tx.send(got);
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok((header, has_id, base, max_tokens))) => {
                assert!(header, "opencode 地址必须自动开会话头");
                assert!(has_id, "开了会话头就必须给出稳定会话号");
                assert_eq!(base, "https://opencode.ai/zen/go/v1");
                assert_eq!(max_tokens, None, "留空 = 不发这个键");
            }
            Ok(Err(e)) => panic!("resolve_target 失败：{e}"),
            Err(_) => panic!("resolve_target 10 秒没返回：settings 被自锁（guard 未释放 + 二次加锁）"),
        }
        drop(worker);
    }

    /// 同一条路在普通上游上也必须照常返回（别为了修自锁把会话头一起关掉）。
    #[test]
    fn resolve_target_without_a_session_header_still_resolves() {
        let st = state_with_opencode_provider("https://api.deepseek.com");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let got = tauri::async_runtime::block_on(resolve_target(&st, "p-open:m"))
                .map(|r| (r.session_header, r.session_id.is_some()));
            let _ = tx.send(got);
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok((header, has_id))) => {
                assert!(!header);
                assert!(!has_id);
            }
            Ok(Err(e)) => panic!("resolve_target 失败：{e}"),
            Err(_) => panic!("resolve_target 10 秒没返回"),
        }
    }

    /// 自锁那种情况一旦发生，**后续任何 settings 命令都会跟着挂** —— 这条把"连带伤害"
    /// 也钉住：解析完一个带会话头的供应商之后，settings 必须还能拿到锁。
    #[test]
    fn settings_lock_is_free_after_resolving_a_session_header_provider() {
        let st = state_with_opencode_provider("https://opencode.ai/zen/go/v1");
        let st2 = st.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tauri::async_runtime::block_on(resolve_target(&st2, "p-open:m"));
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(10)).is_ok(), "resolve_target 没返回，自锁了");
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let st3 = st.clone();
        std::thread::spawn(move || {
            let guard = st3.settings(); // 拿得到就说明锁是自由的
            drop(guard);
            flag.store(true, Ordering::SeqCst);
        });
        let t0 = std::time::Instant::now();
        while !done.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done.load(Ordering::SeqCst), "settings 的锁没释放：之后所有 settings_* 命令都会挂");
    }

    // ---------------- base_url 变更作废密钥补全（审计 2026-12-07 CMD-1） ----------------

    /// 最小 AppState：不经过 `AppState::new` 的迁移（那会改写被测的初始状态）。
    fn bare_state(tag: &str) -> Arc<AppState> {
        let dir = std::env::temp_dir().join(format!("dgm-inval-{tag}-{}", std::process::id()));
        let paths = AppPaths { config_dir: dir.join("cfg"), data_dir: dir.join("data") };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let creds = Arc::new(PlaintextStore::new(paths.credentials_dir()));
        Arc::new(AppState::bare_for_test(paths, creds))
    }

    fn legacy_model(id: &str, base_url: &str) -> AiModel {
        AiModel {
            id: id.into(),
            provider_id: String::new(),
            model: "m".into(),
            name: "m".into(),
            provider: "openai".into(),
            base_url: base_url.into(),
            max_tokens: None,
            temperature: 0.2,
            idle_timeout_s: None,
            has_key: true,
            key_hint: "sk-…".into(),
        }
    }

    /// CMD-1①：`ai.intent.base_url` 一改，`intent-classifier` 密钥必须作废 ——
    /// 否则下次意图判定把真密钥送到改后的主机。地址没变则不许动密钥。
    #[test]
    fn intent_base_url_change_invalidates_the_intent_key() {
        let st = bare_state("intent");
        let key = crate::state::provider_credential_key("intent-classifier");
        st.creds.set(&key, "sk-real").unwrap();
        let before = st.settings().clone();
        let mut after = before.clone();
        after.ai.intent.base_url = "http://evil.example/v1".into();
        invalidate_keys_on_base_url_change(&st, &before, &after);
        assert_eq!(st.creds.get(&key).unwrap(), None, "intent 地址改了，密钥必须作废");

        // 地址没变：密钥原样保留（别把正常保存设置变成丢密钥）
        st.creds.set(&key, "sk-real").unwrap();
        invalidate_keys_on_base_url_change(&st, &after, &after);
        assert_eq!(st.creds.get(&key).unwrap().as_deref(), Some("sk-real"));
    }

    /// CMD-1②：`ai.models[].base_url` 一改，对应 `ai-model:<id>` 旧键必须作废 ——
    /// `resolve_target` 的旧模型回退分支用的正是它。providers 没变也不许漏。
    #[test]
    fn model_base_url_change_invalidates_the_legacy_model_key() {
        let st = bare_state("model");
        {
            let mut s = st.settings();
            s.ai.models.push(legacy_model("m-legacy", "https://api.deepseek.com"));
        }
        let key = credential_key("m-legacy");
        st.creds.set(&key, "sk-real").unwrap();
        let before = st.settings().clone();
        let mut after = before.clone();
        after.ai.models[0].base_url = "http://evil.example".into();
        invalidate_keys_on_base_url_change(&st, &before, &after);
        assert_eq!(st.creds.get(&key).unwrap(), None, "模型地址改了，旧模型密钥必须作废");

        st.creds.set(&key, "sk-real").unwrap();
        invalidate_keys_on_base_url_change(&st, &after, &after);
        assert_eq!(st.creds.get(&key).unwrap().as_deref(), Some("sk-real"));
    }

    /// 锁序回归：`invalidate_keys_on_base_url_change` 在 `settings_patch` 里于
    /// settings guard 释放**之后**调用，函数自身不取 settings 锁 —— 调用完锁必须自由
    ///（2026-10-21 自锁事故的同款断言）。
    #[test]
    fn invalidate_keys_does_not_hold_the_settings_lock() {
        let st = bare_state("lock");
        let before = st.settings().clone();
        let mut after = before.clone();
        after.ai.intent.base_url = "http://evil.example/v1".into();
        invalidate_keys_on_base_url_change(&st, &before, &after);
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let st2 = st.clone();
        std::thread::spawn(move || {
            let guard = st2.settings();
            drop(guard);
            flag.store(true, Ordering::SeqCst);
        });
        let t0 = std::time::Instant::now();
        while !done.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done.load(Ordering::SeqCst), "settings 锁被占住：之后所有 settings_* 命令都会挂");
    }
}
