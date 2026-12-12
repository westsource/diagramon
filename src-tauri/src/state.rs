//! 应用状态：会话、设置、凭据库、HTTP 客户端、AI 取消登记、工作区与 autosave 计时。
//!
//! 整体用 `Arc<AppState>` 交给 Tauri 管理：异步命令需要把状态搬进 `spawn` 的任务里，
//! `tauri::State<'_, T>` 活在调用栈上搬不走，所以命令里统一 `state.inner().clone()`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use app_core::Session;
use app_ipc::{AiProvider, Settings, WorkspaceInfo};
use platform::{AppPaths, CredentialStore};

/// 现在（毫秒）。**毫秒是前后端唯一的单位**：前端 `Date.now()`、`RecentEntry.opened_at`
/// 的比较（`sidebar.recentWhen` / `dialogs.openedWhen` 都是 `Date.now() - ts`）、
/// 「按文件记着的渲染选项」的时刻，全用它。
///
/// `opened_at` 以前在 Rust 侧写的是 `as_secs()`，前端按毫秒读 —— 磁盘上那份"最近打开"
/// 于是显示成几万天前（自检看不见：它只验证返回值，不验证这个字段的语义）。
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 工作区：根目录 + 扫描结果 + 正在跑的监视器。
///
/// 三者绑在一起换（打开新目录 = 停旧的、换根、重扫），所以放同一个锁里，
/// 不会出现"根换了但监视的还是旧目录"这种中间态。
#[derive(Default)]
pub struct WorkspaceState {
    pub root: Option<PathBuf>,
    pub info: WorkspaceInfo,
    /// 换目录或关工作区时 drop 它 ⇒ 线程收到停止位退出
    pub watcher: Option<crate::watcher::WatchHandle>,
}

pub struct AppState {
    pub session: Mutex<Session>,
    pub settings: Mutex<Settings>,
    pub paths: AppPaths,
    pub creds: Arc<dyn CredentialStore>,
    pub http: reqwest::Client,
    /// 按"空闲多久算死"（秒）分档缓存的 AI 客户端。`read_timeout` 只能设在客户端上，
    /// 所以每个档位必须有自己的实例 —— 见 `http_for_idle`。
    http_idle: Mutex<HashMap<u64, reqwest::Client>>,
    /// 正在跑的 AI 请求：request_id → 取消标志
    pub cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// 正在跑的工作区搜索：request_id → 取消标志
    pub search_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pub workspace: Mutex<WorkspaceState>,
    /// autosave：doc_id → 到期时刻（改正文时登记，后台线程到点落盘）
    pub autosave: Mutex<HashMap<String, Instant>>,
    /// 未落盘文档的草稿目录
    pub recovery_dir: PathBuf,
    /// 按文件记着的渲染选项（外观 / 布局）：打开文件时恢复，用户一改就落盘
    pub render_opts: Mutex<app_core::render_opts::Store>,
    /// 识图截屏的冻结帧（框选期间有效）
    pub vision: crate::vision::Frames,
    /// 第二个实例转交进来、但前端还没接手的文件。
    ///
    /// 单实例回调里 `emit("open://paths")` 解决的是"界面已就绪"的情况；如果第二个实例
    /// 恰好在首帧之前到（双击得早、更新后重启期间），事件没人订阅就直接丢了 ——
    /// 用户看到的就是"应用起来了，刚才双击的文件没打开"。这里先入队，前端订阅完成后
    /// 用 `take_pending_opens` 取走，事件与队列两条路至少有一条能送达。
    pub pending_opens: Mutex<Vec<String>>,
}

/// 旧版只有 `ai.models`，每行自带 provider/base_url/密钥。
/// 这里把相同的 `(provider, base_url)` 合成一个供应商，并把模型密钥搬到供应商键下。
pub(crate) fn migrate_ai_providers(s: &mut Settings, creds: &dyn CredentialStore) -> bool {
    let mut changed = false;
    let mut next = s.ai.providers.len() + 1;
    for i in 0..s.ai.models.len() {
        if !s.ai.models[i].provider_id.is_empty() {
            continue;
        }
        let kind = s.ai.models[i].provider.clone();
        let base = s.ai.models[i].base_url.clone();
        if kind.is_empty() || base.is_empty() {
            continue;
        }
        let session_header = ai::provider::is_opencode_base(&base);
        let existing = s
            .ai
            .providers
            .iter()
            .find(|p| p.provider == kind && p.base_url == base)
            .map(|p| p.id.clone());
        let provider_id = match existing {
            Some(id) => id,
            None => {
                let id = format!("p-legacy-{next}");
                next += 1;
                // 旧设置里 `0` 表示"没填过"：老代码把它补成 500000（一个必然被严格型
                // 上游拒掉的值），现在一律当作"留空 = 不发这个键"。
                let legacy_max_tokens = s.ai.models[i].max_tokens.filter(|n| *n > 0);
                s.ai.providers.push(AiProvider {
                    id: id.clone(),
                    name: legacy_provider_name(&kind, &base),
                    provider: kind,
                    base_url: base,
                    max_tokens: legacy_max_tokens,
                    temperature: if s.ai.models[i].temperature == 0.0 { 0.2 } else { s.ai.models[i].temperature },
                    idle_timeout_s: s.ai.models[i].idle_timeout_s,
                    // 旧配置没有这个字段：按地址识别 opencode，迁移后即可用
                    session_header,
                    has_key: false,
                    key_hint: String::new(),
                });
                id
            }
        };
        s.ai.models[i].provider_id = provider_id;
        changed = true;
    }
    for p in &s.ai.providers {
        let has_provider_key = matches!(creds.get(&provider_credential_key(&p.id)), Ok(Some(_)));
        if !has_provider_key {
            for m in s.ai.models.iter().filter(|m| m.provider_id == p.id) {
                if let Ok(Some(secret)) = creds.get(&credential_key(&m.id)) {
                    if creds.set(&provider_credential_key(&p.id), &secret).is_ok() {
                        break;
                    }
                }
            }
        }
        // 供应商键已就位后，其下所有模型的旧 `ai-model:` 键都是冗余副本 —— 一律删
        // （审计 2026-12-07 CMD-1）：留着任何一把，"把该模型 provider_id 清空 +
        // base_url 改到攻击者主机"的 settings_patch 就能经 resolve_target 的旧模型
        // 回退分支把真密钥外发。只删"复制源那把"堵不住兄弟模型的残留键。
        if matches!(creds.get(&provider_credential_key(&p.id)), Ok(Some(_))) {
            for m in s.ai.models.iter().filter(|m| m.provider_id == p.id) {
                let _ = creds.delete(&credential_key(&m.id));
            }
        }
    }
    changed
}

fn legacy_provider_name(kind: &str, base_url: &str) -> String {
    if kind == "ollama" {
        return "Ollama（本机）".to_string();
    }
    let host = base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    match host {
        "api.openai.com" => "OpenAI".to_string(),
        "api.deepseek.com" => "DeepSeek".to_string(),
        "api.siliconflow.cn" => "硅基流动".to_string(),
        "" => "自定义".to_string(),
        other => {
            let label = other
                .trim_start_matches("www.")
                .trim_start_matches("api.")
                .split('.')
                .next()
                .unwrap_or("自定义");
            let mut chars = label.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => "自定义".to_string(),
            }
        }
    }
}

impl AppState {
    pub fn new(paths: AppPaths, creds: Arc<dyn CredentialStore>) -> Self {
        let mut settings = app_core::settings::load(&paths.settings_file());
        if migrate_ai_providers(&mut settings, creds.as_ref()) {
            let _ = app_core::settings::save(&paths.settings_file(), &settings);
        }
        // 默认池的空闲档 = BYOK 的默认档（90s，见 `ai::provider::idle_timeout_for`）：
        // 云网关、以及没填空闲超时的 openai / custom 模型都落到这一档。
        let http = http_client(ai::provider::idle_timeout_for("openai", None));
        let recovery_dir = app_core::recovery::dir_for(&paths.data_dir);
        let render_opts = app_core::render_opts::load(&paths.render_opts_file());
        Self {
            session: Mutex::new(Session::default()),
            settings: Mutex::new(settings),
            paths,
            creds,
            http,
            http_idle: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            search_cancels: Mutex::new(HashMap::new()),
            workspace: Mutex::new(WorkspaceState::default()),
            autosave: Mutex::new(HashMap::new()),
            recovery_dir,
            render_opts: Mutex::new(render_opts),
            vision: crate::vision::Frames::new(),
            pending_opens: Mutex::new(Vec::new()),
        }
    }

    /// 测试用最小构造：不读盘、不跑迁移（`new` 会改写被测的初始状态）。
    /// `http_idle` 是私有字段，commands 的回归测试只能经这里构造。
    #[cfg(test)]
    pub(crate) fn bare_for_test(paths: AppPaths, creds: Arc<dyn CredentialStore>) -> Self {
        Self {
            session: Mutex::new(Session::default()),
            settings: Mutex::new(Settings::default()),
            paths,
            creds,
            http: reqwest::Client::new(),
            http_idle: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            search_cancels: Mutex::new(HashMap::new()),
            workspace: Mutex::new(WorkspaceState::default()),
            autosave: Mutex::new(HashMap::new()),
            recovery_dir: PathBuf::new(),
            render_opts: Mutex::new(app_core::render_opts::Store::default()),
            vision: crate::vision::Frames::new(),
            pending_opens: Mutex::new(Vec::new()),
        }
    }

    pub fn session(&self) -> MutexGuard<'_, Session> {
        lock(&self.session)
    }

    /// 第二个实例送来的文件先入队（同一路径只留一份），等前端 `take_pending_opens` 取走。
    pub fn queue_open_paths(&self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let mut q = lock(&self.pending_opens);
        for p in paths {
            if !q.iter().any(|x| x == &p) {
                q.push(p);
            }
        }
    }

    /// 前端订阅完 `open://paths` 后调用：把"事件发出时还没人听"的路径取走。
    pub fn take_pending_open_paths(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.pending_opens))
    }

    /// 取设置。**不可重入**：`std::sync::Mutex` 没有可重入语义，guard 还活着的同一段代码里
    /// 再调一次就是**同线程二次加锁 ⇒ 永久自锁**，而且之后所有 `settings_*` 命令一起挂死。
    /// 要读多处就一次读出来，或者用块把 guard 圈住（`resolve_target` 踩过一次，
    /// 见那里的注释与 `resolve_tests` 里的回归测试）。
    pub fn settings(&self) -> MutexGuard<'_, Settings> {
        lock(&self.settings)
    }

    /// 取一个"空闲上限 = `idle`"的 AI HTTP 客户端。
    ///
    /// 为什么要有"每个空闲档一个实例"这回事：reqwest 的 `read_timeout` **只能在
    /// `ClientBuilder` 上设**（不能按请求覆盖），所以"多久收不到字节算死"是**客户端实例**
    /// 的属性 —— 每个模型的空闲上限不同，就只能落到不同实例上。
    ///
    /// 缓存是必须的，不是优化：不缓存就是每轮对话新建一个连接池（TLS 会话、socket 全作废）。
    /// 默认档（90s：云网关 + 没填空闲超时的 BYOK 模型）直接复用 `http`，不另建池。
    pub fn http_for_idle(&self, idle: std::time::Duration) -> reqwest::Client {
        if idle == ai::provider::idle_timeout_for("openai", None) {
            return self.http.clone(); // `Client` 内部是 Arc，clone 很便宜
        }
        lock(&self.http_idle)
            .entry(idle.as_secs())
            .or_insert_with(|| http_client(idle))
            .clone()
    }

    pub fn cancels(&self) -> MutexGuard<'_, HashMap<String, Arc<AtomicBool>>> {
        lock(&self.cancels)
    }

    pub fn search_cancels(&self) -> MutexGuard<'_, HashMap<String, Arc<AtomicBool>>> {
        lock(&self.search_cancels)
    }

    pub fn workspace(&self) -> MutexGuard<'_, WorkspaceState> {
        lock(&self.workspace)
    }

    pub fn render_opts(&self) -> MutexGuard<'_, app_core::render_opts::Store> {
        lock(&self.render_opts)
    }

    pub fn autosave(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        lock(&self.autosave)
    }

    pub fn persist_settings(&self, s: &Settings) -> Result<(), String> {
        app_core::settings::save(&self.paths.settings_file(), s)
    }

    /// 交给前端之前，把密钥状态**现算**一遍：
    /// 磁盘上的 `has_key` 可能是别的机器留下的，只有凭据库说了算。
    pub fn hydrate_models(&self, s: &mut Settings) {
        for p in &mut s.ai.providers {
            match self.creds.get(&provider_credential_key(&p.id)) {
                Ok(Some(secret)) => {
                    p.has_key = true;
                    p.key_hint = platform::mask(&secret);
                }
                _ => {
                    p.has_key = false;
                    p.key_hint = String::new();
                }
            }
        }
        for m in &mut s.ai.models {
            if let Some(p) = s.ai.providers.iter().find(|p| p.id == m.provider_id) {
                m.has_key = p.has_key;
                m.key_hint = p.key_hint.clone();
                continue;
            }
            match self.creds.get(&credential_key(&m.id)) {
                Ok(Some(secret)) => {
                    m.has_key = true;
                    m.key_hint = platform::mask(&secret);
                }
                _ => {
                    m.has_key = false;
                    m.key_hint = String::new();
                }
            }
        }
    }

    /// 记一条最近打开（去重、置顶）。
    ///
    /// **不设上限**（2026-10-22 用户要求）：以前截断到 50 条，展不开更早的记录。现在按路径去重、
    /// 新记录插到最前，条数只受"用户真的打开过多少个不同文件"约束。
    /// 界面上的短名单（欢迎页 5 条、菜单 6 条、侧栏 8 条）照旧只取前几条；
    /// 「文件打开历史」窗口按页懒加载，不再一次渲染整表。
    /// 一条几十字节 × 去重后的文件数，settings.json 的体积可以忽略。
    pub fn remember_recent(&self, path: &str, name: &str, format: app_ipc::FormatId) {
        let mut s = self.settings();
        s.recent.retain(|r| r.path != path);
        s.recent.insert(
            0,
            app_ipc::RecentEntry {
                path: path.to_string(),
                name: name.to_string(),
                format,
                opened_at: now_ms(),
                cloud_id: String::new(),
                cloud_path: String::new(),
            },
        );
        let snapshot = s.clone();
        drop(s);
        let _ = self.persist_settings(&snapshot);
    }

    /// 记一条云端文档的「最近打开」。
    ///
    /// 云文档没有磁盘路径，`path` 留空，去重键是 `cloud_id`；其余语义与
    /// `remember_recent` 一致（置顶、不设上限、写失败只吞掉不报错）。
    pub fn remember_recent_cloud(
        &self,
        cloud_id: &str,
        name: &str,
        format: app_ipc::FormatId,
        cloud_path: &str,
    ) {
        if cloud_id.is_empty() {
            return;
        }
        let mut s = self.settings();
        s.recent.retain(|r| r.cloud_id != cloud_id);
        s.recent.insert(
            0,
            app_ipc::RecentEntry {
                path: String::new(),
                name: name.to_string(),
                format,
                opened_at: now_ms(),
                cloud_id: cloud_id.to_string(),
                cloud_path: cloud_path.to_string(),
            },
        );
        let snapshot = s.clone();
        drop(s);
        let _ = self.persist_settings(&snapshot);
    }

    /// 记下某个文件的渲染选项（外观 / 布局）并落盘 —— 下次打开这个文件就恢复它。
    ///
    /// `from` 是"这份文档原来的路径"（另存为 / 首次保存时给）：记录跟着文件走，
    /// 否则旧文件的记录会永远留着、新文件打开还是默认。
    ///
    /// 与 `remember_recent` 一样**吞掉写失败**：这只是一份"记住上次选择"的缓存，
    /// 磁盘写不进去不该让用户的一次下拉选择报错。
    pub fn remember_render_opts(
        &self,
        from: Option<&str>,
        to: &str,
        opts: app_core::render_opts::DocOpts,
    ) {
        let mut store = self.render_opts();
        if let Some(old) = from {
            if old != to {
                store.forget(old);
            }
        }
        store.set(to, opts, now_ms());
        let snapshot = store.clone();
        drop(store);
        let _ = app_core::render_opts::save(&self.paths.render_opts_file(), &snapshot);
    }

    /* ---------------- autosave 计时 ---------------- */

    /// 正文改动后登记到期时刻（毫秒阈值来自设置）。
    ///
    /// 只有 `editor.autosave` 开启时 `doc_set_body` 才会调用它；关闭时正文只留内存。
    pub fn mark_autosave(&self, doc_id: &str) {
        let ms = self.settings().editor.autosave_ms.max(500);
        self.autosave()
            .insert(doc_id.to_string(), Instant::now() + std::time::Duration::from_millis(ms as u64));
    }

    pub fn cancel_autosave(&self, doc_id: &str) {
        self.autosave().remove(doc_id);
    }

    /* ---------------- 写路径守卫（fs scope） ---------------- */

    /// 写文件前的守门。
    ///
    /// 规则只有一条：**打开着工作区、且设置里开了"限制在工作区内"时**，
    /// 目标必须落在工作区根内（或本来就是已打开文档所在的那个文件）。
    ///
    /// 默认不开这条：自由「另存为」到桌面是常见需求，开成默认只会莫名挡住人。
    /// 但工作区界面自己的写操作（新建/重命名/删除）**永远**经
    /// `workspace::resolve_in_root`，那条路不受这个开关影响 —— 它本来就出不去。
    pub fn check_writable(&self, path: &Path) -> Result<(), String> {
        let restrict = self.settings().editor.restrict_to_workspace;
        if !restrict {
            return Ok(());
        }
        let root = self.workspace().root.clone();
        let Some(root) = root else {
            return Ok(()); // 没有边界可对照
        };
        if app_core::workspace::inside(&root, path) {
            return Ok(());
        }
        // 例外：这个文件本来就是会话里开着的（用户只是把它存回原处）
        let s = self.session();
        if s.id_by_path(&path.to_string_lossy()).is_some() {
            return Ok(());
        }
        Err(format!(
            "「限制在工作区内」已开启，不能写到工作区外：{}（可在 设置 → 编辑器 里关掉）",
            path.display()
        ))
    }
}

/// 按"空闲多久算死"造一个 HTTP 客户端。
///
/// `idle` 落在 `read_timeout` 上：**每次读单独计时、读到就重置** —— 连接卡死（收不到任何字节）
/// 到这个上限即报错，而"慢但活着"的流不受影响。它与下面的总 deadline 互补。
fn http_client(idle: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        // 总超时（整请求一刀切）：普通请求的兜底。
        // **流式 AI 请求不能吃这个值** —— 思考型模型一条流跑 5 分钟+很正常，
        // 撞上它就是"网络请求失败：error decoding response body"（真机实录
        // 2026-10-16：改图流恰好在 300s 整被掐死，ai_usage 记 299.9s cancelled，
        // 连续两天两笔）。stream_chat 里已按请求把总超时放宽到 30 分钟。
        .timeout(std::time::Duration::from_secs(300))
        .read_timeout(idle)
        .build()
        .unwrap_or_default()
}

/// 一个模型对应一条凭据记录（**v3.8.4 及以前**；现在只用于迁移时读取旧键）。
pub fn credential_key(model_id: &str) -> String {
    format!("ai-model:{model_id}")
}

/// 一个供应商对应一条凭据记录（密钥填一次，模型共用）。
pub fn provider_credential_key(provider_id: &str) -> String {
    format!("ai-provider:{provider_id}")
}

/// 云网关令牌在凭据库里的键名。**令牌永不回前端**（cloud.rs 的头注释）。
pub const CLOUD_ACCESS_KEY: &str = "cloud:access-token";
pub const CLOUD_REFRESH_KEY: &str = "cloud:refresh-token";

/// 中毒的锁也要能用：设置/会话是纯数据，没有"写一半"的中间态。
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod migrate_tests {
    use super::*;
    use platform::PlaintextStore;

    /// 审计 2026-12-07 CMD-1：迁移把模型密钥复制到供应商键下之后，**旧 `ai-model:` 键
    /// 必须删掉** —— 留着它，"清空 provider_id + base_url 改到攻击者主机"的 settings_patch
    /// 就能经 `resolve_target` 的旧模型回退分支把真密钥外发。
    #[test]
    fn migration_deletes_the_legacy_model_key_after_copying() {
        let dir = std::env::temp_dir().join(format!("dgm-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let creds = PlaintextStore::new(dir.clone());
        let mut s = Settings::default();
        s.ai.models.push(app_ipc::AiModel {
            id: "m-old".into(),
            provider_id: String::new(),
            model: "deepseek-chat".into(),
            name: "deepseek-chat".into(),
            provider: "openai".into(),
            base_url: "https://api.deepseek.com".into(),
            max_tokens: None,
            temperature: 0.2,
            idle_timeout_s: None,
            has_key: true,
            key_hint: "sk-…".into(),
        });
        creds.set(&credential_key("m-old"), "sk-real").unwrap();

        assert!(migrate_ai_providers(&mut s, &creds));
        let pid = &s.ai.models[0].provider_id;
        assert!(!pid.is_empty(), "迁移必须给模型挂上供应商");
        assert_eq!(
            creds.get(&provider_credential_key(pid)).unwrap().as_deref(),
            Some("sk-real"),
            "密钥必须已复制到供应商键下"
        );
        assert_eq!(creds.get(&credential_key("m-old")).unwrap(), None, "旧模型键必须已删除");

        // 幂等：再跑一次不重建供应商、不报错
        let providers_before = s.ai.providers.len();
        migrate_ai_providers(&mut s, &creds);
        assert_eq!(s.ai.providers.len(), providers_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// CMD-1 补全：供应商键**已存在**时，其下兄弟模型残留的旧 `ai-model:` 键也必须删 ——
    /// 只删"复制源那把"堵不住"清空另一个模型的 provider_id + 改它的 base_url"这条路。
    #[test]
    fn migration_deletes_sibling_legacy_keys_when_provider_key_exists() {
        let dir = std::env::temp_dir().join(format!("dgm-migrate-sib-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let creds = PlaintextStore::new(dir.clone());
        let mut s = Settings::default();
        s.ai.providers.push(app_ipc::AiProvider {
            id: "p1".into(),
            name: "DeepSeek".into(),
            provider: "openai".into(),
            base_url: "https://api.deepseek.com".into(),
            max_tokens: None,
            temperature: 0.2,
            idle_timeout_s: None,
            session_header: false,
            has_key: true,
            key_hint: String::new(),
        });
        // 两个模型都已挂到供应商下；供应商键已就位，但两把旧键还残留。
        for id in ["m-a", "m-b"] {
            s.ai.models.push(app_ipc::AiModel {
                id: id.into(),
                provider_id: "p1".into(),
                model: "deepseek-chat".into(),
                name: "deepseek-chat".into(),
                provider: "openai".into(),
                base_url: "https://api.deepseek.com".into(),
                max_tokens: None,
                temperature: 0.2,
                idle_timeout_s: None,
                has_key: true,
                key_hint: String::new(),
            });
            creds.set(&credential_key(id), "sk-leftover").unwrap();
        }
        creds.set(&provider_credential_key("p1"), "sk-real").unwrap();

        migrate_ai_providers(&mut s, &creds);
        assert_eq!(
            creds.get(&provider_credential_key("p1")).unwrap().as_deref(),
            Some("sk-real"),
            "已有供应商密钥不许被覆盖"
        );
        assert_eq!(creds.get(&credential_key("m-a")).unwrap(), None, "兄弟旧键 m-a 必须删");
        assert_eq!(creds.get(&credential_key("m-b")).unwrap(), None, "兄弟旧键 m-b 必须删");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
