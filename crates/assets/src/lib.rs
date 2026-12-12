//! 资产服务：把自定义协议 URL 路径映射到磁盘上的文件。
//!
//! **为什么整个应用都走自定义协议**（而不是只用它供资产）：
//! 外壳页与五个承载页（drawio / Excalidraw / graphviz / mermaid / d2）因此**同源**，
//! 于是 iframe 通信不受跨源限制，离线守卫也只需管一个 origin。
//! Windows 上 origin 是 `http://dgm.localhost/`，其它平台是 `dgm://localhost/`
//! （见 `src-tauri` 的 `webview_url`）。
//!
//! 挂载点沿用 dev2.0 的四个并新增 `d2`、`mermaid-elk` 与 `plantuml`：`/drawio/`、`/excalidraw/`、
//! `/graphviz/`、`/mermaid/`、`/d2/`、`/mermaid-elk/`、`/plantuml/`；其余路径落到前端产物目录
//! （`/` → `index.html`），从而外壳与资产同源。

use std::path::{Component, Path, PathBuf};

/// 一个资产挂载点。落在这些前缀下的请求会去挂载目录取，而不是前端产物目录。
pub const MOUNTS: [&str; 7] = ["drawio", "excalidraw", "graphviz", "mermaid", "d2", "mermaid-elk", "plantuml"];

/// 各挂载点的入口文件。判断"这个目录像不像源工作树"只看入口在不在 ——
/// 空壳目录（仓库根下曾有 `Assets/{drawio,…}/` 这种）不能被当成资产在位的证据。
const MOUNT_ENTRY: [(&str, &str); 7] = [
    ("drawio", "index.html"),
    ("excalidraw", "index.html"),
    ("graphviz", "graphviz.js"),
    ("mermaid", "mermaid.min.js"),
    ("d2", "index.js"),
    ("mermaid-elk", "mermaid-layout-elk.esm.js"),
    ("plantuml", "plantuml.js"),
];

/// 资源根集合。
#[derive(Debug, Clone)]
pub struct AssetRoots {
    /// 前端产物目录（`index.html` 与 js/css）。根路径 `/` 映射到 `index.html`。
    pub ui: PathBuf,
    /// 源工作树**根**：其下 `tools/<挂载点>/` 就是取资产脚本的产物（五个挂载点全在里面）。
    ///
    /// 开发期直接复用已经拉好的那份，避免在仓库里多存一份 105MB。
    /// 发布形态靠 `packaged`，不依赖它。
    pub source_tree: Option<PathBuf>,
    /// 随包资产根：其下按挂载点建同名子目录（`assets/drawio/` …）。
    pub packaged: Option<PathBuf>,
}

impl AssetRoots {
    /// 探测可用根：环境变量优先，其次从 `ui` 目录向上找仓库布局。
    ///
    /// * `DIAGRAMON_ASSETS_DIR` → 随包资产根（含 `drawio/` 等子目录）
    /// * `DIAGRAMON_SOURCE_TREE` → 源工作树**根**（其下有 `tools/<挂载点>/`）
    ///
    /// 向上找的判据是"某层祖先的 `tools/<挂载点>/<入口>` 存在"，不再按目录名猜。
    /// （2026-10-17 之前这里找的是旧客户端仓库 `client/`；那个仓库已删除，
    /// 现在唯一的工作树就是 `client2/tools/`。宁可 `source_tree` 为 `None`
    /// —— 请求照常 404、原因写在日志里 —— 也不要静默指到一份停更的副本。）
    pub fn detect(ui: PathBuf) -> Self {
        let packaged = dir_with_subdirs(std::env::var_os("DIAGRAMON_ASSETS_DIR").map(PathBuf::from))
            .or_else(|| dir_with_subdirs(Some(ui.join("../assets"))))
            .or_else(|| dir_with_subdirs(Some(ui.join("assets"))));

        let source_tree = std::env::var_os("DIAGRAMON_SOURCE_TREE")
            .map(PathBuf::from)
            .filter(|p| has_tools_layout(p))
            .or_else(|| find_tools_ancestor(&ui));

        Self {
            ui,
            source_tree,
            packaged,
        }
    }

    /// 某个挂载点的磁盘目录：随包优先，缺则退回源工作树。
    pub fn mount_dir(&self, mount: &str) -> Option<PathBuf> {
        if let Some(p) = &self.packaged {
            let d = p.join(mount);
            if d.is_dir() {
                return Some(d);
            }
        }
        let c = self.source_tree.as_ref()?;
        // 五个挂载点在源工作树里布局一致：`tools/<挂载点>/`。
        // （旧仓库把 mermaid 单独放在 `Assets/` 下，那个特例随 `client/` 一起删了。）
        let d = c.join("tools").join(mount);
        d.is_dir().then_some(d)
    }
}

/// `root/tools/<挂载点>/<入口>` 里**有任一个**存在 → 认为这是可用的源工作树。
fn has_tools_layout(root: &Path) -> bool {
    MOUNT_ENTRY
        .iter()
        .any(|(m, e)| root.join("tools").join(m).join(e).is_file())
}

/// 从 `start` 起逐级向上找最近的、`tools/<挂载点>` 已有产物的祖先目录。
fn find_tools_ancestor(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if has_tools_layout(dir) {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// 若目录存在且至少含一个挂载点子目录，则认作资产根。
fn dir_with_subdirs(dir: Option<PathBuf>) -> Option<PathBuf> {
    let dir = dir?;
    if dir.is_dir() && MOUNTS.iter().any(|m| dir.join(m).is_dir()) {
        Some(dir)
    } else {
        None
    }
}

/// URL 路径 → 磁盘文件。返回 `None` 表示 404。
///
/// 路径已做百分号解码。四道防线（1~3 见 2026-10-17 审计 F-1，4 见 2026-11-03 审计 H-3）：
/// 1. **反斜杠一律拒绝** —— `%5C` 解码成 `\` 后，Windows 把它当分隔符，
///    按 `/` 切分的 `..` 检查会被穿透（`/drawio/..%5Csecret` 可落到挂载根外）；
///    URL 路径里本来就不该出现反斜杠（UNC 的 `\\` 顺带挡掉）。
/// 2. 按 `/` 切分的 `..` 段一律拒绝。
/// 3. **绝对路径拒绝** —— `Path::join` 遇到 `C:/x` 会整体替换基目录
///    （`/drawio/C:/Windows/win.ini` 直达任意盘），`is_absolute` 兜住。
/// 4. **前缀/根组件拒绝 + 结果侧收口** —— 第 3 条挡不住 Windows 的**盘符相对路径**
///    `C:foo`：它 `is_absolute()` 与 `has_root()` **都是 false**（盘符后没有分隔符），
///    但 `Path::join` 遇到 `Component::Prefix` 同样整体替换基目录，而按 `/` 切出来的
///    段是 `C:..`，也不等于 `..` ⇒ 三道词法防线全漏（实测 `/C:%2e%2e/SECRET.txt`
///    读出了根外文件）。所以按**首个组件**判 prefix/根，再对 join 结果做
///    `canonicalize` 包含性校验（顺带堵 junction / symlink）。
pub fn resolve(roots: &AssetRoots, url_path: &str) -> Option<PathBuf> {
    let decoded = percent_encoding::percent_decode_str(url_path.trim_start_matches('/'))
        .decode_utf8()
        .ok()?
        .into_owned();

    if decoded.contains('\\') {
        return None;
    }

    if decoded.split('/').any(|seg| seg == "..") {
        return None;
    }

    let mut segs = decoded.splitn(2, '/');
    let first = segs.next().unwrap_or("");
    let rest = segs.next().unwrap_or("");

    let (dir, rel) = if MOUNTS.contains(&first) {
        (roots.mount_dir(first)?, rest.to_string())
    } else {
        (roots.ui.clone(), decoded.clone())
    };

    let rel = if rel.is_empty() { "index.html" } else { &rel };
    let rel_path = Path::new(rel);
    // 首个组件是盘符/UNC 前缀或根 → 一律拒。`is_absolute` 挡 `C:/x`；`has_root` 再挡
    // Windows 上 `/x` 这种"无盘符但有根"的形态（join 同样会整体替换基目录，落到当前盘的根）；
    // 两者都挡不住 `C:foo`（盘符相对路径）—— 它既非绝对也无根，但 join 遇到 prefix 组件
    // 就整体替换基目录（审计 2026-11-03 H-3）。按组件判，与 workspace::resolve_in_root 对齐。
    if matches!(
        rel_path.components().next(),
        Some(Component::Prefix(_)) | Some(Component::RootDir)
    ) {
        return None;
    }
    if rel_path.is_absolute() || rel_path.has_root() {
        return None;
    }
    let candidate = dir.join(rel_path);
    if !candidate.is_file() {
        return None;
    }
    // 结果侧收口：规范化后必须仍在挂载根之内。词法检查挡不住 junction / symlink
    // 指出去的目录，也挡不住将来某条新形态的相对路径 —— 这一道是兜底。
    // 只在命中真文件后做一次（每次请求就这两个 syscall，不按路径段数放大）。
    // 目录规范化不出来（挂载根被删/不可读）就当 404，不放行。
    let base = std::fs::canonicalize(&dir).ok()?;
    let real = std::fs::canonicalize(&candidate).ok()?;
    real.starts_with(&base).then_some(candidate)
}

/// 由扩展名推断 MIME（`text/html` 等）；未知回退 `application/octet-stream`。
///
/// WebView 对这个很敏感：`.js` 给错 MIME 会被按 `text/plain` 拒绝执行。
pub fn mime_for(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 搭一棵临时资产树：`<root>/{ui,packaged}/…`。
    fn fixture(tag: &str) -> (PathBuf, AssetRoots) {
        let root = std::env::temp_dir().join(format!("dgm-assets-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ui = root.join("ui");
        let packaged = root.join("packaged");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::create_dir_all(packaged.join("drawio")).unwrap();
        std::fs::write(ui.join("index.html"), b"<html></html>").unwrap();
        std::fs::write(ui.join("app.js"), b"console.log(1)").unwrap();
        std::fs::write(packaged.join("drawio/index.html"), b"<mxfile/>").unwrap();
        (
            root.clone(),
            AssetRoots {
                ui,
                source_tree: None,
                packaged: Some(packaged),
            },
        )
    }

    #[test]
    fn root_maps_to_ui_index() {
        let (root, r) = fixture("root");
        assert_eq!(resolve(&r, "/").unwrap(), r.ui.join("index.html"));
        assert_eq!(resolve(&r, "/app.js").unwrap(), r.ui.join("app.js"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mount_prefix_wins_over_ui() {
        let (root, r) = fixture("mount");
        let got = resolve(&r, "/drawio/index.html").unwrap();
        assert!(got.ends_with("packaged/drawio/index.html"), "got {got:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// 挂载点目录里的相对路径（子目录）也要能取到 —— drawio 的资源全在 `js/`、`styles/` 下。
    #[test]
    fn nested_path_inside_a_mount() {
        let (root, r) = fixture("nested");
        let p = r.packaged.as_ref().unwrap().join("drawio/js/App.js");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"// app").unwrap();
        assert_eq!(resolve(&r, "/drawio/js/App.js").unwrap(), p);
        let _ = std::fs::remove_dir_all(root);
    }

    /// 挂载点根（`/drawio`，无尾斜杠）要落到该挂载点的 index.html，而不是前端产物。
    #[test]
    fn bare_mount_falls_back_to_its_index() {
        let (root, r) = fixture("bare");
        let got = resolve(&r, "/drawio").unwrap();
        assert!(got.ends_with("packaged/drawio/index.html"), "got {got:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_traversal_and_missing() {
        let (root, r) = fixture("safe");
        assert!(resolve(&r, "/../secret").is_none());
        assert!(resolve(&r, "/drawio/../../secret").is_none());
        assert!(resolve(&r, "/nope.js").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// 审计 F-1 回归：`%5C`（反斜杠）解码后绕过按 `/` 的 `..` 检查 ——
    /// Windows 上 `Path::join` 把 `\` 当分隔符，曾实测落到挂载根之外。
    #[test]
    fn rejects_backslash_traversal_via_percent_encoding() {
        let (root, r) = fixture("bslash");
        std::fs::create_dir_all(r.packaged.as_ref().unwrap().join("secret")).unwrap();
        std::fs::write(
            r.packaged.as_ref().unwrap().join("secret/win.ini"),
            b"x",
        )
        .unwrap();
        // 挂载点内、前端产物目录两条路都要堵死
        assert!(resolve(&r, "/drawio/..%5Csecret%5Cwin.ini").is_none());
        assert!(resolve(&r, "/..%5C..%5Csecret%5Cwin.ini").is_none());
        assert!(resolve(&r, "/drawio/..\\secret\\win.ini").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// 审计 F-1 回归（第二形态）：`Path::join` 遇绝对路径会整体替换基目录，
    /// `/drawio/C:/Windows/win.ini` 不得直达任意盘。
    #[test]
    fn rejects_absolute_path_in_relative_part() {
        let (root, r) = fixture("abs");
        // Windows 上 `C:/x` 是绝对路径；`/x`（无盘符有根）在 Windows 上也会被
        // join 整体替换 —— 两种都要挡。非 Windows 上再补一个经典的 `/etc`。
        assert!(resolve(&r, "/drawio/C:/Windows/win.ini").is_none());
        assert!(resolve(&r, "/C:/Windows/win.ini").is_none());
        assert!(resolve(&r, "/drawio//etc/passwd").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// 审计 H-3 回归：Windows **盘符相对路径**（`C:foo`）`is_absolute()` 与 `has_root()`
    /// 都是 false，但 `Path::join` 遇到 prefix 组件会整体替换基目录；段是 `C:..` 也不等于
    /// `..` ⇒ F-1 的三道词法防线全漏（实测 `/C:%2e%2e/SECRET.txt` 读出了根外文件）。
    #[test]
    fn rejects_drive_relative_prefix_in_relative_part() {
        let (root, r) = fixture("drv");
        // 根外放一份真文件：守卫一旦漏掉，它就会被当成资产取出去
        std::fs::write(root.join("SECRET.txt"), b"top secret").unwrap();
        assert!(resolve(&r, "/C:x").is_none());
        assert!(resolve(&r, "/C:%2e%2e/x").is_none());
        assert!(resolve(&r, "/C:../x").is_none());
        assert!(resolve(&r, "/drawio/C:../x").is_none());
        assert!(resolve(&r, "/drawio/C:%2e%2e/x").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// 审计 H-3 回归（实证形态）：盘符相对路径指向一个**确实存在**的根外文件。
    ///
    /// 用测试进程自己的 CWD 造出这一形态（`<盘符>:Cargo.toml` 按该盘的当前目录解析）——
    /// 修复前 `join` 会整体替换基目录并命中真文件，`resolve` 返回 `Some`。
    /// 前两条断言把"机制前提"钉住，免得后面那条只是"恰好没这个文件"。
    #[cfg(windows)]
    #[test]
    fn rejects_drive_relative_path_to_a_real_file_outside_the_roots() {
        let (root, r) = fixture("drvreal");
        let cwd = std::env::current_dir().expect("测试进程总有 CWD");
        let Some(Component::Prefix(pfx)) = cwd.components().next() else {
            panic!("CWD 不带盘符前缀，这条测试的前提不成立：{cwd:?}");
        };
        let prefix = pfx.as_os_str().to_string_lossy().into_owned();
        let name = std::fs::read_dir(&cwd)
            .expect("CWD 可读")
            .flatten()
            .find_map(|e| {
                e.file_type()
                    .ok()
                    .filter(|t| t.is_file())
                    .map(|_| e.file_name().to_string_lossy().into_owned())
            })
            .expect("CWD 下至少有一个普通文件");
        let rel = format!("{prefix}{name}");
        assert!(Path::new(&rel).is_file(), "前提：{rel} 得真能读到根外文件");
        assert!(
            !r.ui.join(Path::new(&rel)).starts_with(&r.ui),
            "前提：join 被 prefix 整体替换"
        );
        assert!(resolve(&r, &format!("/{rel}")).is_none(), "前端产物目录这条路要堵死");
        assert!(resolve(&r, &format!("/drawio/{rel}")).is_none(), "挂载点这条路也要堵死");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn percent_decoding() {
        let (root, r) = fixture("pct");
        std::fs::write(r.ui.join("a b.js"), b"x").unwrap();
        assert!(resolve(&r, "/a%20b.js").is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mime_by_extension() {
        assert_eq!(mime_for(Path::new("x.html")), "text/html");
        assert_eq!(mime_for(Path::new("x.js")), "text/javascript");
        assert_eq!(mime_for(Path::new("x.woff2")), "font/woff2");
        assert_eq!(mime_for(Path::new("x.unknownext")), "application/octet-stream");
    }

    /// 源工作树缺 `packaged` 时的回退：五个挂载点一律去 `tools/<挂载点>/`。
    #[test]
    fn source_tree_fallback_uses_tools_subdirs() {
        let root = std::env::temp_dir().join(format!("dgm-assets-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("repo");
        std::fs::create_dir_all(src.join("tools/mermaid")).unwrap();
        std::fs::create_dir_all(src.join("tools/graphviz")).unwrap();
        std::fs::write(src.join("tools/mermaid/mermaid.min.js"), b"// mermaid").unwrap();
        std::fs::write(src.join("tools/graphviz/graphviz.js"), b"// gv").unwrap();

        let roots = AssetRoots {
            ui: root.join("ui"),
            source_tree: Some(src.clone()),
            packaged: None,
        };
        assert_eq!(roots.mount_dir("mermaid").unwrap(), src.join("tools/mermaid"));
        assert_eq!(roots.mount_dir("graphviz").unwrap(), src.join("tools/graphviz"));
        assert!(roots.mount_dir("drawio").is_none(), "没拉过的挂载点应为 None");
        let _ = std::fs::remove_dir_all(root);
    }

    /// 向上找源工作树：从 `ui` 出发要能认出 `repo/tools/<挂载点>`，并且**只认入口文件**——
    /// 空壳目录（`Assets/{drawio,…}/` 那种历史遗留）不算数。
    #[test]
    fn finds_tools_root_by_walking_up() {
        let root = std::env::temp_dir().join(format!("dgm-assets-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let ui = repo.join("ui");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::create_dir_all(repo.join("tools/drawio")).unwrap();
        std::fs::write(repo.join("tools/drawio/index.html"), b"<html></html>").unwrap();

        assert_eq!(find_tools_ancestor(&ui).unwrap(), repo);
        // 只有空壳目录时不算
        std::fs::remove_file(repo.join("tools/drawio/index.html")).unwrap();
        assert!(find_tools_ancestor(&ui).is_none(), "空壳目录不能当成资产在位");
        let _ = std::fs::remove_dir_all(root);
    }
}
