//! 云网关客户端：登录、云端文档列表 / 存 / 取 / 删。
//!
//! **令牌永不回前端**：access/refresh 都存凭据库（同 AI 密钥，Windows 上是 DPAPI），
//! 前端只拿账户快照与文档列表。这样"已登录"是一个事实陈述，不是一个可被页面
//! 伪造的状态。
//!
//! 服务端口径（`service/` 仓库，camelCase JSON）：
//!   `POST /auth/login` → `AuthOut{user, tokens, membership}`（`membership` 带存储额度）
//!   `GET  /documents`  → `DocumentListOut{items, hasMore, quota}`
//!   `PUT  /documents/{id}`（**新建与更新同一入口**，`If-Match: 0` = 仅当不存在时创建）
//!   `GET  /documents/{id}` → 内联 content
//!   `DELETE /documents/{id}`
//!   `GET  /folders`    → `FolderListOut{items}`（平铺、不含根）
//!   `POST /folders`    → `FolderOut`（新建**可为空**的目录）
//!   `GET  /ai/models`  → `AiModelListOut{data:[{id, displayName, supportsVision, maxOutput}]}`
//!                        （**按账号权益过滤**；没权益就是 `data: []` + 200，不是 403）
//!   `POST /ai/chat/completions` → OpenAI 兼容 SSE（网关在客户端眼里就是**一个 OpenAI 兼容
//!                        provider**，所以能直接复用 `crates/ai` 的整条流式路径）
//!
//! **令牌续期**：access token 是短命 JWT（服务端默认 30 分钟）。带鉴权的请求收到 401
//! 时用 refresh token 静默换新再重试一次（`authed_send`）；`access_token()` 本身也会在
//! 令牌过期时先续期（覆盖不经过 authed_send 的 AI 网关路径）。服务端口径：
//!   `POST /auth/refresh`（RefreshIn{refreshToken, deviceId}）→ AuthOut，与登录同包络；
//!   **refresh 是轮换制**——每次刷新都吊销旧 refresh token，且重用已吊销的令牌会
//!   吊销整个 family（所有设备登出）⇒ 刷新必须把**新 refreshToken 写回**，
//!   且必须串行（全局锁，见 refresh_tokens）。
//!
//! 全部 `async` + 返回有意义的值（见 commands.rs 的返回值约定）。

use std::sync::Arc;

use serde_json::{json, Value};

use app_core::cloudmap::{
    account_of, doc_of, folder_of, gateway_model_of, jwt_exp_seconds, str_of, u64_of,
    unix_now_seconds,
};
use app_ipc::{
    CloudAccount, CloudDoc, CloudDocBody, CloudDocList, CloudFolder, CloudFolderList, CloudStatus,
    FormatId, GatewayModelList, ShareInfo, ShareList,
};
use tauri::State;

use crate::state::{AppState, CLOUD_ACCESS_KEY, CLOUD_REFRESH_KEY};

type R<T> = Result<T, String>;

const ACCESS_KEY_HEADER: &str = "Authorization";

/// 把 doc_id 编码成安全的 URL 路径段（审计 F-8）。id 正常是 uuid，但它是
/// 从响应体/前端来的字符串——防御性编码，`/` `?` `#` `%` 等进不了路径语义。
///
/// `.` 也编码（审计 2026-12-07 CMD-7）。**但只编码不够**：reqwest 底层的 url crate
/// 按 WHATWG 规则先把 `%2E` 解码回 `.` 再做点段消除 —— 实测 `%2E%2E` 与 `..` 一样
/// 被消除到上级路径。所以纯点段必须在编码后**显式拒绝**（见 `checked_path_seg`），
/// 否则携 Bearer 的 PUT/DELETE 仍会落到 `{api_base}/`。
fn enc_path_seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 编码 + 拒纯点段（审计 2026-12-07 CMD-7）。`.`/`..` 不是合法文档/分享 id，
/// 而 url crate 会把它们（含 `%2E` 编码形态）消除掉、把请求打到别的路径 ——
/// 这里 fail-closed，宁可报错也不发一个落点不受控的带鉴权请求。
fn checked_path_seg(s: &str) -> R<String> {
    let t = s.trim();
    if t == "." || t == ".." {
        return Err("文档/分享 id 不合法".into());
    }
    Ok(enc_path_seg(t))
}

/// 会话**确实**续不下去了（refresh token 被服务端拒绝/不存在）时的统一文案。
/// 命令层靠 `.contains()` 识别这个串来广播 `cloud://changed`，改文案必须同步 —— 所以收成常量。
pub const ERR_SESSION_EXPIRED: &str = "登录已过期，请重新登录（活动栏「账户」）";

/// 续期失败是否**网络问题**（连不上云网关）。网络问题 ≠ 会话死了：
/// 旧 access token 在服务端眼里可能还有效，不能拿一次断网当掉线处理。
/// 判据就是 `refresh_tokens` 网络错误的固定前缀（那一句只有网络路径会拼）。
pub fn is_network_failure(err: &str) -> bool {
    err.starts_with("连不上")
}

/// 会话已死时的统一收尾：清掉本地令牌。**清是关键** —— 令牌还躺在凭据库里的话，
/// `cloud_status` 会继续报"已登录"，于是出现用户看到的怪象：
/// 侧栏明明登录着，AI 一调就报 token 过期（2026-10-16 用户反馈）。清掉之后，
/// 下一次 `cloud_status` 就是如实的"未登录"。
pub fn clear_session(state: &AppState) {
    let _ = state.creds.delete(CLOUD_ACCESS_KEY);
    let _ = state.creds.delete(CLOUD_REFRESH_KEY);
}

/// 解析当前应使用的 **API 根**。
///
/// 自动探测（用户要求）：缓存命中（`cloud.api_base` 且仍以当前配置的根开头）直接用；
/// 否则按候选顺序探测 `GET {候选}/config`（公开端点，非 404 = API 在这个前缀下），
/// 命中后持久化到设置，之后不再探测。用户改了 `base_url` 会因前缀不匹配自动重探。
async fn resolve_api_base(state: &AppState) -> R<String> {
    let root = app_core::cloudmap::normalize_root(&state.settings().cloud.base_url);
    if root.is_empty() {
        return Err("云网关未配置：先在 设置 → 云端 里填服务地址".into());
    }
    let cached = state.settings().cloud.api_base.clone();
    if !cached.is_empty() && cached.starts_with(&root) {
        return Ok(cached);
    }
    for cand in app_core::cloudmap::api_base_candidates(&root) {
        let url = format!("{cand}/config");
        let hit = state
            .http
            .get(&url)
            .send()
            .await
            .map(|r| r.status().as_u16() != 404)
            .unwrap_or(false);
        if hit {
            let mut s = state.settings().clone();
            s.cloud.api_base = cand.clone();
            state.persist_settings(&s).map_err(|e| e.to_string())?;
            *state.settings() = s;
            return Ok(cand);
        }
    }
    Err(format!(
        "在 {root} 下没找到 Diagramon API（探测过 /v1 与根路径）——请确认服务地址是否正确"
    ))
}

async fn access_token(state: &AppState) -> R<String> {
    let token = state
        .creds
        .get(CLOUD_ACCESS_KEY)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "尚未登录云网关".to_string())?;
    // access token 是短命 JWT（默认 30 分钟）。**过期就先续期**——
    // 云网关 AI 那条路不经过 authed_send，全靠这里把"拿令牌"做成"保证拿到能用的令牌"。
    // 续期失败要分两种（2026-10-16）：
    //   - **网络不通**：把旧令牌交出去，调用方收到 401 后走各自的处理
    //     （authed_send 会再试一次续期，AI 对话则如实报 401）；
    //   - **服务端拒绝**（refresh token 已吊销/过期）：会话是真的死了 —— 清掉本地令牌
    //     并给出统一文案，别把一段必死的旧令牌交出去再让用户看一眼裸的 401。
    if let Some(exp) = jwt_exp_seconds(&token) {
        if exp <= unix_now_seconds() {
            return match refresh_tokens(state).await {
                Ok(t) => Ok(t),
                Err(e) if is_network_failure(&e) => Ok(token),
                Err(_) => {
                    clear_session(state);
                    Err(ERR_SESSION_EXPIRED.into())
                }
            };
        }
    }
    Ok(token)
}


/**
 * 用 refresh token 换一对新令牌（`POST /auth/refresh`），返回新 access token。
 *
 * 服务端有两条**必须遵守**的口径（见 `service/app/services/auth.py::refresh`）：
 *   - **轮换**：每次刷新都把旧 refresh token 置为已吊销（`revoked_at`），新令牌挂回
 *     同一 family —— 所以**必须把返回的新 refreshToken 存回去**，否则下一次刷新
 *     就在用已吊销的令牌，服务端按"重用"处理 → **吊销整个 family**，
 *     用户在所有设备上被登出。
 *   - **重用检测**：因此并发刷新是危险的（后到的请求会撞上刚被吊销的旧令牌）。
 *     用全局锁串行化，且**拿到锁之后再读一次**凭据库 —— 它可能已被别的线程轮换。
 *
 * 还有一条：refresh **绑定设备**（`deviceId` 与登录时不一致 → DEVICE_MISMATCH），
 * 所以这里带的是登录时持久化的 `cloud.device_id`。
 */
/// 命令层也要用它（AI 网关 401 时续期一次再重试），所以是 crate 内公开。
pub(crate) async fn refresh_tokens(state: &AppState) -> R<String> {
    // 跨 .await 持有 ⇒ 必须用 tokio 的异步锁（std MutexGuard 不是 Send，
    // 而 tauri 的 async command 要求 future 是 Send —— 编译器会直接拦下）。
    static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = REFRESH_LOCK.lock().await;

    let refresh = state
        .creds
        .get(CLOUD_REFRESH_KEY)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| ERR_SESSION_EXPIRED.to_string())?;
    let device_id = state.settings().cloud.device_id.trim().to_string();
    if device_id.is_empty() {
        return Err(ERR_SESSION_EXPIRED.into());
    }
    let body = json!({ "refreshToken": refresh, "deviceId": device_id });
    // 续期请求**自己发**，不经过 call_json/authed_send —— 这不是偷懒：
    // call_json → authed_send → access_token → refresh_tokens 会构成 async 递归环
    // （E0733），而且"续期调用绝不能再触发续期"本来就该是**结构性**的不变量，
    // 不是靠 auth=false 参数在运行时小心维持的。
    let base = resolve_api_base(state).await?;
    let url = format!("{base}/auth/refresh");
    let resp = state
        .http
        .request(reqwest::Method::POST, &url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("连不上云网关（{url}）：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("detail"))
                    .and_then(|m| m.as_str().map(|s| s.to_string()))
            })
            .unwrap_or_else(|| text.chars().take(200).collect());
        return Err(format!("云网关 {status}：{detail}"));
    }
    let v = serde_json::from_str::<Value>(&text)
        .map_err(|e| format!("云网关响应不是合法 JSON：{e}"))?;

    let tokens = v.get("tokens").cloned().unwrap_or(Value::Null);
    let access = str_of(&tokens, &["accessToken"]);
    let new_refresh = str_of(&tokens, &["refreshToken"]);
    if access.is_empty() {
        return Err("云网关没有返回新令牌".into());
    }
    state.creds.set(CLOUD_ACCESS_KEY, &access).map_err(|e| e.to_string())?;
    // 新 refresh token **必须**写回（见上面的轮换口径）
    if !new_refresh.is_empty() {
        state.creds.set(CLOUD_REFRESH_KEY, &new_refresh).map_err(|e| e.to_string())?;
    }
    Ok(access)
}

/**
 * 发一次**带鉴权**的请求；收到 401 时用 refresh token 静默续期，再试一次。
 *
 * 返回原始的 (status, body) —— **错误语义由调用方解释**：call_json 管 JSON
 * 错误体，cloud_doc_save 要把 409 响应里的 contentHash/updatedAt 原样透传给
 * 前端（那是"云端已被别的设备改过"的冲突现场），所以这里不做任何包装。
 *
 * 续期失败（没有 refresh token / 服务端拒绝）就把一句用户能懂的话交出去，
 * 不再重试 —— 服务端已经明确说了"这个会话续不下去"。
 */
async fn authed_send(
    state: &AppState,
    method: reqwest::Method,
    url: &str,
    body: Option<&Value>,
    extra_headers: &[(&str, String)],
) -> R<(reqwest::StatusCode, String)> {
    let mut token = Some(access_token(state).await?);
    let mut refreshed = false;
    loop {
        let mut req = state.http.request(method.clone(), url);
        if let Some(t) = &token {
            req = req.header(ACCESS_KEY_HEADER, format!("Bearer {t}"));
        }
        for (k, v) in extra_headers {
            req = req.header(*k, v);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("连不上云网关（{url}）：{e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        // 401 = access token 过期/被吊销。只重试一次：续期成功就用新令牌重发；
        // 续不下去说明 refresh token 也死了，重试只会得到同样的 401。
        if status.as_u16() == 401 && !refreshed {
            refreshed = true;
            match refresh_tokens(state).await {
                Ok(t) => {
                    token = Some(t);
                    continue;
                }
                Err(_) => return Err(ERR_SESSION_EXPIRED.into()),
            }
        }
        return Ok((status, text));
    }
}

/// 一个 HTTP 调用的统一出口：状态码 / 网络 / 协议错误都变成**能看懂的一句话**。
pub(crate) async fn call_json(
    state: &AppState,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    auth: bool,
) -> R<Value> {
    let base = resolve_api_base(state).await?;
    let url = format!("{base}{path}");
    let (status, text) = if auth {
        // 带鉴权的走 authed_send：401 会先静默续期一次
        authed_send(state, method, &url, body.as_ref(), &[]).await?
    } else {
        // 不带鉴权的（登录 / 续期 / 登出）原样发 —— 续期调用绝不能再走续期路径
        let mut req = state.http.request(method, &url);
        if let Some(b) = &body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("连不上云网关（{url}）：{e}"))?;
        (resp.status(), resp.text().await.unwrap_or_default())
    };
    if !status.is_success() {
        // 服务端的错误体带 code/message；取不到就把状态码原样交出来
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("detail"))
                    .and_then(|m| m.as_str().map(|s| s.to_string()))
            })
            .unwrap_or_else(|| text.chars().take(200).collect());
        return Err(format!("云网关 {status}：{detail}"));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str::<Value>(&text).map_err(|e| format!("云网关响应不是合法 JSON：{e}"))
}

/* ------------------------------------------------------------------ 命令 */

/// 登录。成功后 access/refresh 进凭据库，返回**账户快照**（不含令牌）。
#[tauri::command]
pub async fn cloud_login(
    state: State<'_, Arc<AppState>>,
    email: String,
    password: String,
) -> R<CloudAccount> {
    // base_url 的检查在 call_json 里做（登录也要先有一个网关地址）
    // 设备标识：首登生成一次并持久化，服务端用它识别这台机器的会话
    let device_id = {
        let s = state.settings();
        if s.cloud.device_id.trim().is_empty() {
            None
        } else {
            Some(s.cloud.device_id.clone())
        }
    };
    let device_id = match device_id {
        Some(id) => id,
        None => {
            // 首登生成一次并持久化。**直接改结构体字段，不手写 JSON 补丁** ——
            // 2026-10-15 的 bug 就是这么来的：这里曾经 `apply_patch(json!({"cloud":
            // {"deviceId": id}}))`，而 settings.json 的字段是 `device_id`（snake_case），
            // 补丁键对不上就被 `apply_patch` 当未知键**静默忽略** ⇒ device_id 永远是空的
            // ⇒ 30 分钟后 access token 一过期就续不了（`/auth/refresh` 绑定设备，
            // 空 deviceId → DEVICE_MISMATCH）⇒ 用户看到的是"登录过，下次启动还是未登录"。
            // 走类型化赋值就不可能再写错键名。
            let id = uuid::Uuid::new_v4().simple().to_string();
            let mut s = state.settings().clone();
            s.cloud.device_id = id.clone();
            state.persist_settings(&s)?;
            *state.settings() = s;
            id
        }
    };

    let body = json!({
        "email": email.trim(),
        "password": password,
        "device": {
            "deviceId": device_id,
            "name": "Diagramon",
            "os": std::env::consts::OS,
            "appVersion": env!("CARGO_PKG_VERSION"),
        }
    });
    let v = call_json(state.inner(), reqwest::Method::POST, "/auth/login", Some(body), false).await?;

    let tokens = v.get("tokens").cloned().unwrap_or(Value::Null);
    let access = str_of(&tokens, &["accessToken"]);
    let refresh = str_of(&tokens, &["refreshToken"]);
    if access.is_empty() {
        return Err("云网关没有返回令牌".into());
    }
    state
        .creds
        .set(CLOUD_ACCESS_KEY, &access)
        .map_err(|e| e.to_string())?;
    if !refresh.is_empty() {
        state
            .creds
            .set(CLOUD_REFRESH_KEY, &refresh)
            .map_err(|e| e.to_string())?;
    }

    Ok(account_of(&v))
}

/// 退出登录。
///
/// 服务端的 `/auth/logout` 靠请求体里的 **refreshToken** 吊销整个会话族 ——
/// 不带它就是个幂等空操作（联调实测：logout 后 access token 仍活到过期）。
/// access token 本身是短命 JWT（默认 30 分钟），服务端不吊销，这是标准 JWT 语义。
///
/// 吊销失败不拦着清本地令牌 —— 用户要的是"退出"，不是"服务端确认退出"。
#[tauri::command]
pub async fn cloud_logout(state: State<'_, Arc<AppState>>) -> R<bool> {
    let refresh = state.creds.get(CLOUD_REFRESH_KEY).map_err(|e| e.to_string())?;
    if let Some(rt) = refresh {
        let body = json!({ "refreshToken": rt });
        let _ = call_json(state.inner(), reqwest::Method::POST, "/auth/logout", Some(body), false).await;
    }
    state.creds.delete(CLOUD_ACCESS_KEY).map_err(|e| e.to_string())?;
    state.creds.delete(CLOUD_REFRESH_KEY).map_err(|e| e.to_string())?;
    Ok(true)
}

/// 云端状态。登录着就去 `/auth/me` 拿一份新的账户快照（顺手校验令牌还有效）。
#[tauri::command]
pub async fn cloud_status(state: State<'_, Arc<AppState>>) -> R<CloudStatus> {
    let base = resolve_api_base(state.inner()).await?;
    let signed_in = state
        .creds
        .get(CLOUD_ACCESS_KEY)
        .map_err(|e| e.to_string())?
        .is_some();
    let account = if signed_in {
        match call_json(state.inner(), reqwest::Method::GET, "/auth/me", None, true).await {
            Ok(v) => Some(account_of(&v)),
            // 令牌失效是很常见的（过期/换密码）：如实报"掉线了"，别假装还登录着
            Err(_) => None,
        }
    } else {
        None
    };
    let signed_in = account.is_some();
    Ok(CloudStatus { signed_in, base_url: base, account })
}

/// 云文档列表。
#[tauri::command]
pub async fn cloud_docs_list(state: State<'_, Arc<AppState>>) -> R<CloudDocList> {
    let v = call_json(state.inner(), reqwest::Method::GET, "/documents?limit=100", None, true).await?;
    let mut items = Vec::new();
    if let Some(arr) = v.get("items").and_then(|x| x.as_array()) {
        for it in arr {
            items.push(doc_of(it));
        }
    }
    let quota = v.get("quota").cloned().unwrap_or(Value::Null);
    Ok(CloudDocList {
        has_more: v.get("hasMore").and_then(|x| x.as_bool()).unwrap_or(false),
        used_bytes: u64_of(&quota, &["usedBytes"]),
        quota_bytes: u64_of(&quota, &["quotaBytes"]),
        items,
    })
}

/// 云端目录全集（`GET /v1/folders`）—— 平铺返回，**不含根**（根由前端补）。
///
/// 为什么必须有它：`cloud_docs_list` 只在文档项里带 `path`，**空目录根本不会出现**，
/// 树就建不起来（缺一层、空目录看不见）。服务端的 folders 路由是"显式目录 ∪ 文档路径隐含的目录"，
/// 正是建树需要的那份全集。
#[tauri::command]
pub async fn cloud_folders(state: State<'_, Arc<AppState>>) -> R<CloudFolderList> {
    let v = call_json(state.inner(), reqwest::Method::GET, "/folders", None, true).await?;
    let mut items = Vec::new();
    if let Some(arr) = v.get("items").and_then(|x| x.as_array()) {
        for it in arr {
            items.push(folder_of(it));
        }
    }
    Ok(CloudFolderList { items })
}

/// 新建目录（**可以是空的**）。路径已存在（显式或文档隐含）→ 服务端 409 `name_taken`。
///
/// 错误原样透传（`call_json` 已把服务端 message 摘出来）—— 客户端不复刻服务端的路径规则。
#[tauri::command]
pub async fn cloud_folder_create(state: State<'_, Arc<AppState>>, path: String) -> R<CloudFolder> {
    let body = json!({ "path": path.trim() });
    let v = call_json(state.inner(), reqwest::Method::POST, "/folders", Some(body), true).await?;
    // 新建时目标目录必然为空（建之前它不在目录全集里），服务端也这么回；仍以响应为准
    Ok(folder_of(&v))
}

/// 存一份文档到云端（新建与更新同一入口；`id` 为空 = 由本机生成新 id）。
///
/// `version` 是**乐观锁**：新建传 0（`If-Match: 0` = 仅当不存在时创建）；
/// 更新必须带上次存/取时拿到的版本号 —— 服务端 `If-Match` **省略 = 仅当不存在时创建**，
/// 省略会直接 409（联调实测踩过）。409 的响应体带 `contentHash/updatedAt`，
/// 原样透传给前端，让用户知道"云端已被别的设备改过"。
///
/// `path` 是目标目录（`""` = 根）：服务端口径是 **null/省略 = 原地不动**，
/// 所以这里始终显式给值 —— 前端"保存到云端"选了哪个目录就落到哪个目录。
///
/// 返回服务端分配的 id 与新版本号，前端要记下来供下次保存用。
#[tauri::command]
pub async fn cloud_doc_save(
    state: State<'_, Arc<AppState>>,
    id: String,
    version: u64,
    name: String,
    path: String,
    format: String,
    body: String,
    force: Option<bool>,
) -> R<CloudDoc> {
    let doc_id = if id.trim().is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        id.trim().to_string()
    };
    let payload = json!({
        "name": name,
        "format": format,
        "payloadKind": "text",
        "content": body,
        "size": body.len(),
        "path": path.trim(),
    });
    let base = resolve_api_base(state.inner()).await?;
    let mut url = format!("{base}/documents/{}", checked_path_seg(&doc_id)?);
    if force.unwrap_or(false) {
        url.push_str("?force=true"); // 409 冲突时用户明确选择"覆盖"
    }
    // 走 authed_send：401 会先静默续期再重试。**错误格式保持原样** ——
    // 409 的响应体带 contentHash/updatedAt，前端靠它提示"云端已被别的设备改过"，
    // 所以这里不能用 call_json（它会把错误体归约成一句 message）。
    let (status, text) = authed_send(
        state.inner(),
        reqwest::Method::PUT,
        &url,
        Some(&payload),
        &[("If-Match", version.to_string())],
    )
    .await?;
    if !status.is_success() {
        return Err(format!("云网关 {status}：{}", text.chars().take(300).collect::<String>()));
    }
    let v = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    let saved_id = {
        let got = str_of(&v, &["id"]);
        if got.is_empty() { doc_id.clone() } else { got }
    };
    Ok(CloudDoc {
        id: saved_id,
        name,
        path: str_of(&v, &["path"]),
        format: FormatId::from_str_opt(&format).unwrap_or(FormatId::Mermaid),
        size: body.len() as u64,
        updated_at: str_of(&v, &["updatedAt"]),
        version: u64_of(&v, &["version"]),
    })
}

/// 取一份云文档的正文。
#[tauri::command]
pub async fn cloud_doc_open(state: State<'_, Arc<AppState>>, id: String) -> R<CloudDocBody> {
    let v = call_json(
        state.inner(),
        reqwest::Method::GET,
        &format!("/documents/{}", checked_path_seg(&id)?),
        None,
        true,
    )
    .await?;
    let body = CloudDocBody {
        id: str_of(&v, &["id"]),
        name: str_of(&v, &["name"]),
        path: str_of(&v, &["path"]),
        format: FormatId::from_str_opt(&str_of(&v, &["format"])).unwrap_or(FormatId::Mermaid),
        body: str_of(&v, &["content"]),
        version: u64_of(&v, &["version"]),
    };
    // 与本地文件一样：取回正文就是"打开"，记一条最近打开（云文档按 cloud_id 去重）。
    state.remember_recent_cloud(&body.id, &body.name, body.format, &body.path);
    Ok(body)
}

#[tauri::command]
pub async fn cloud_doc_delete(state: State<'_, Arc<AppState>>, id: String) -> R<bool> {
    call_json(
        state.inner(),
        reqwest::Method::DELETE,
        &format!("/documents/{}", checked_path_seg(&id)?),
        None,
        true,
    )
    .await?;
    Ok(true)
}

/// 「用户后台」的免登录入口：现换一张一次性票据，返回**控制台自己域上的地址**。
///
/// 客户端只把地址交回前端、由系统浏览器打开 —— 不在 WebView 里导航，也不碰控制台的
/// Cookie/凭据：票据 60 秒有效且一次性，控制台拿它建自己的会话（与在线版同一条链路）。
#[tauri::command]
pub async fn cloud_console_url(state: State<'_, Arc<AppState>>) -> R<String> {
    let v = call_json(
        state.inner(),
        reqwest::Method::POST,
        "/auth/sso/console",
        Some(json!({})),
        true,
    )
    .await?;
    let url = str_of(&v, &["url"]);
    if url.is_empty() {
        return Err("云网关没有返回用户后台地址（sso/console）".into());
    }
    Ok(url)
}


/// 「使用在线版」的免登录入口：现签一张 `audience=web` 的 60 秒一次性票据，返回带 `?sso=` 的地址。
///
/// 与控制台入口同一条链路（`/auth/sso/web`，Bearer 鉴权）：浏览器里原本没登录也能直接
/// 进去 —— 在线版启动时用 `?sso=` 兑换成自己的 Cookie 会话。语言只传 zh-CN / en-US，
/// 服务端会再归一化一次（不把任意串带进跳转地址）。
#[tauri::command]
pub async fn cloud_online_url(state: State<'_, Arc<AppState>>, lang: String) -> R<String> {
    let lang = if lang.trim().to_ascii_lowercase().starts_with("en") { "en-US" } else { "zh-CN" };
    let v = call_json(
        state.inner(),
        reqwest::Method::POST,
        &format!("/auth/sso/web?lang={lang}"),
        Some(json!({})),
        true,
    )
    .await?;
    let url = str_of(&v, &["url"]);
    if url.is_empty() {
        return Err("云网关没有返回在线版地址（sso/web）".into());
    }
    Ok(url)
}

/* --------------------------------------------------------------- 只读分享 */

/// 创建一条只读分享链接。`expires_days = None` = 永久；`password` 空串/None = 无口令。
///
/// 服务端返回**完整 URL**（`{web_app_url}/s/{token}`）：域名只存在服务端一处，
/// 客户端不拼第二份，换域名时不用重发客户端。
#[tauri::command]
pub async fn share_create(
    state: State<'_, Arc<AppState>>,
    document_id: String,
    expires_days: Option<u32>,
    password: Option<String>,
    layout: Option<String>,
    look: Option<String>,
) -> R<ShareInfo> {
    // 渲染选项随分享一起存：分享页要按分享者当时的布局/外观渲染，
    // 而不是客户端默认布局（否则同一张图在链接里长得不一样）。
    let body = json!({
        "documentId": document_id,
        "expiresDays": expires_days,
        "password": password.unwrap_or_default(),
        "layout": layout,
        "look": look,
    });
    let v = call_json(state.inner(), reqwest::Method::POST, "/shares", Some(body), true).await?;
    serde_json::from_value(v).map_err(|e| format!("分享响应格式不对：{e}"))
}

#[tauri::command]
pub async fn share_list(state: State<'_, Arc<AppState>>) -> R<ShareList> {
    let v = call_json(state.inner(), reqwest::Method::GET, "/shares", None, true).await?;
    serde_json::from_value(v).map_err(|e| format!("分享列表格式不对：{e}"))
}

#[tauri::command]
pub async fn share_revoke(state: State<'_, Arc<AppState>>, id: String) -> R<bool> {
    call_json(
        state.inner(),
        reqwest::Method::DELETE,
        &format!("/shares/{}", checked_path_seg(&id)?),
        None,
        true,
    )
    .await?;
    // async 命令不许返回单元类型（文件头红线，审计 2026-12-07 CMD-2）：
    // `Ok(())` 的响应会被 WebView2/wry 静默丢弃，前端 await 永不结算。
    Ok(true)
}

/* --------------------------------------------------------------- 云网关 AI */

/// 云网关的**可用模型别名**（`GET /v1/ai/models`）。
///
/// 登录后才有；无 AI 权益时服务端回 `200 + data: []`（**不是 403**），
/// 所以空列表是**正常结果**，前端要按"当前账号没有可用别名"呈现，而不是报错。
#[tauri::command]
pub async fn ai_gateway_models(state: State<'_, Arc<AppState>>) -> R<GatewayModelList> {
    let v = call_json(state.inner(), reqwest::Method::GET, "/ai/models", None, true).await?;
    let mut items = Vec::new();
    if let Some(arr) = v.get("data").and_then(|x| x.as_array()) {
        for it in arr {
            items.push(gateway_model_of(it));
        }
    }
    Ok(GatewayModelList { items })
}

/// 把网关**别名**解析成一次对话所需的 `Resolved`。
///
/// 这里每个参数都是**推导**出来的，用户没填过任何一项：
///   - `base_url` = `{api_base}/ai`；`endpoint()` 再补 `/chat/completions`，
///     与服务端权威路径 `/v1/ai/chat/completions` 对上（客户端填到 `…/v1/ai` 就够）；
///   - `api_key` = **当前 access token，现取现用**：短命 JWT（默认 30 分钟）、
///     不落进设置、不进前端（同 BYOK 密钥的规矩）；
///   - `max_tokens` / `temperature` 一律 `None`：服务端按"所选候选 × 档位"自己钳，
///     客户端填数只会把档位允许的长回答截短（见 `ai::Resolved` 的注释）。
pub async fn gateway_resolved(state: &AppState, alias: &str) -> R<ai::Resolved> {
    let alias = alias.trim();
    if alias.is_empty() {
        return Err("云网关模型别名为空".into());
    }
    let base = resolve_api_base(state).await?;
    let token = access_token(state).await?;
    Ok(ai::Resolved {
        provider: "openai".into(),
        base_url: format!("{base}/ai"),
        model: alias.to_string(),
        api_key: Some(token),
        max_tokens: None,
        temperature: None,
        // 云网关那条不由模型配置决定：服务端自己发心跳（`ai_stream_heartbeat_s`），
        // 客户端保持默认档即可 —— 别写死数字，走同一个解析器。
        idle_timeout: ai::provider::idle_timeout_for("openai", None),
        // 会话头由服务端按 user+alias 生成；客户端不要叠一个自己的。
        session_header: false,
        session_id: None,
        extra_headers: Vec::new(),
    })
}

#[cfg(test)]
mod enc_tests {
    use super::{checked_path_seg, enc_path_seg};

    /// 审计 2026-12-07 CMD-7：`.` 不再进白名单，全部百分号编码。
    #[test]
    fn dots_are_percent_encoded() {
        assert_eq!(enc_path_seg(".."), "%2E%2E");
        assert_eq!(enc_path_seg("."), "%2E");
        assert_eq!(enc_path_seg("a..b"), "a%2E%2Eb");
        for seg in ["..", ".", "...", "a/../../b"] {
            let enc = enc_path_seg(seg);
            assert!(!enc.contains('.'), "点必须全部编码：{seg} -> {enc}");
        }
    }

    /// CMD-7 关键：**只编码不够**。reqwest 底层 url crate 按 WHATWG 先解码 `%2E`
    /// 再做点段消除 —— `%2E%2E` 与 `..` 一样被消除到上级。纯点段必须显式拒绝。
    #[test]
    fn pure_dot_segments_are_rejected_not_just_encoded() {
        // 实证 url crate 的点段消除（编码形态也逃不掉）：这正是必须拒的原因。
        let encoded = reqwest::Url::parse(&format!(
            "https://x.example/v1/documents/{}",
            enc_path_seg("..")
        ))
        .unwrap();
        assert_eq!(encoded.path(), "/v1/", "url crate 确实会消除 %2E%2E（所以只编码不够）");

        // 守卫：纯点段 fail-closed，不发落点不受控的带鉴权请求。
        assert!(checked_path_seg("..").is_err());
        assert!(checked_path_seg(".").is_err());
        assert!(checked_path_seg("  ..  ").is_err(), "trim 后仍是纯点段也要拒");
        // 正常 id 放行。
        assert_eq!(checked_path_seg("550e8400-e29b").unwrap(), "550e8400-e29b");
        assert_eq!(checked_path_seg("a..b").unwrap(), "a%2E%2Eb", "非纯点段只编码不拒");
    }

    /// 正常 id（uuid / 常见字符）不受影响；其余保留字符照旧编码（F-8 口径不变）。
    #[test]
    fn normal_ids_and_reserved_chars_keep_their_encoding() {
        assert_eq!(enc_path_seg("550e8400-e29b-41d4_a716~x"), "550e8400-e29b-41d4_a716~x");
        assert_eq!(enc_path_seg("a/b?c#d%e"), "a%2Fb%3Fc%23d%25e");
        assert_eq!(enc_path_seg("中文"), "%E4%B8%AD%E6%96%87");
    }
}
