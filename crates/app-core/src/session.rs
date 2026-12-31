//! 会话：打开的文档集合与当前活动文档。
//!
//! 脏标记**不靠标志位传递**：每个条目记一份 `saved`（最后一次落盘的正文），
//! `dirty` 永远是 `doc.body != saved` 算出来的 —— 这样"改了又改回去"会正确地变回干净，
//! 不会像布尔标志那样一路脏下去。

use std::path::Path;

use app_ipc::{Doc, DocKind, FormatId, Session as SessionPayload, ViewMode};

use crate::document;
use crate::format;

pub struct Entry {
    pub doc: Doc,
    /// 最后一次落盘（或"出生时"）的正文，用于算 dirty
    saved: String,
    /// 这一次改动是否被 `hold` 摘出了后台持久化（AI 应用/转换产物）。
    /// 下一次普通 `doc_set_body` 或保存会清掉它。
    hold: bool,
}

impl Entry {
    fn new(doc: Doc) -> Self {
        let saved = doc.body.clone();
        Self { doc, saved, hold: false }
    }

    pub fn is_dirty(&self) -> bool {
        self.doc.body != self.saved
    }

    /// 保存成功后收口：把当前正文记为已落盘。
    pub fn mark_saved(&mut self) {
        self.saved = self.doc.body.clone();
        self.doc.dirty = false;
        self.hold = false;
    }

    /// 新建文档"出生即脏"：`saved` 记成空串，于是 body（默认正文）≠ saved 恒成立。
    fn born_dirty(doc: Doc) -> Self {
        Self { doc, saved: String::new(), hold: false }
    }
}

#[derive(Default)]
pub struct Session {
    entries: Vec<Entry>,
    active: Option<String>,
    untitled_seq: u32,
}

impl Session {
    /// 新建一个未落盘文档并激活。
    pub fn new_doc(&mut self, format: FormatId) -> Doc {
        self.untitled_seq += 1;
        let id = format!("untitled-{}", self.untitled_seq);
        let doc = document::untitled(id, format, self.untitled_seq);
        let id = doc.id.clone();
        self.entries.push(Entry::born_dirty(doc));
        self.active = Some(id.clone());
        self.get(&id).cloned().expect("刚插入")
    }

    /// 打开一组路径。已打开的（同 path）不重复开，只激活。
    /// 返回 (成功打开的 id 列表, 失败的 (路径, 原因) 列表)。
    pub fn open_paths(&mut self, paths: &[String]) -> (Vec<String>, Vec<(String, String)>) {
        let mut opened = Vec::new();
        let mut failed = Vec::new();
        for raw in paths {
            let p = Path::new(raw);
            let normalized = raw.replace('\\', "/");
            if let Some(e) = self.entries.iter_mut().find(|e| e.doc.path.as_deref() == Some(normalized.as_str())) {
                self.active = Some(e.doc.id.clone());
                opened.push(e.doc.id.clone());
                continue;
            }
            self.untitled_seq += 1;
            let id = format!("doc-{}", self.untitled_seq);
            match document::from_path(id, p) {
                Ok(doc) => {
                    let id = doc.id.clone();
                    self.entries.push(Entry::new(doc));
                    self.active = Some(id.clone());
                    opened.push(id);
                }
                Err(err) => failed.push((raw.clone(), err.to_string())),
            }
        }
        (opened, failed)
    }

    pub fn close(&mut self, id: &str) -> bool {
        let Some(idx) = self.entries.iter().position(|e| e.doc.id == id) else {
            return false;
        };
        self.entries.remove(idx);
        if self.active.as_deref() == Some(id) {
            // 关掉活动页后落到"原位置或其前一个"，与旧客户端一致
            self.active = self
                .entries
                .get(idx.saturating_sub(1).min(self.entries.len().saturating_sub(1)))
                .map(|e| e.doc.id.clone());
            if self.entries.is_empty() {
                self.active = None;
            }
        }
        true
    }

    pub fn activate(&mut self, id: &str) -> bool {
        if self.entries.iter().any(|e| e.doc.id == id) {
            self.active = Some(id.to_string());
            true
        } else {
            false
        }
    }

    pub fn get(&self, id: &str) -> Option<&Doc> {
        self.entries.iter().find(|e| e.doc.id == id).map(|e| &e.doc)
    }

    /// 按磁盘路径找已打开的文档 id（路径一律正斜杠比较）。
    /// watcher 收到外部改动时要靠它把"哪个文件"对到"哪个标签页"。
    pub fn id_by_path(&self, path: &str) -> Option<String> {
        let want = path.replace('\\', "/");
        self.entries
            .iter()
            .find(|e| e.doc.path.as_deref().map(|p| p.replace('\\', "/")) == Some(want.clone()))
            .map(|e| e.doc.id.clone())
    }

    /// 关掉窗口后重启：把草稿仓里的未落盘文档收进会话。
    ///
    /// 收进来的文档**仍是脏的**（它确实还没落盘），名字保持原样 ——
    /// 界面会标注"上次未保存"，让用户自己决定存哪儿。
    pub fn adopt_draft(&mut self, id: String, name: String, format: FormatId, body: String) -> Doc {
        // 让新建编号跳过已恢复的号，否则会撞 id
        if let Some(n) = id.rsplit('-').next().and_then(|s| s.parse::<u32>().ok()) {
            self.untitled_seq = self.untitled_seq.max(n);
        }
        let body = document::normalize_newlines(body);
        // 配色块随正文进草稿，但 `Doc.scheme` 不在 `Draft` 里：不从这里认回来，
        // 重启后未保存文档顶栏会显示「配色 · 无」、源码窗格色块也退回默认色系
        // （预览仍照正文块渲染，于是像"配色没生效"）。块即真源。
        let scheme = crate::palette::block_palette(&body, format);
        let doc = Doc {
            id,
            path: None,
            kind: DocKind::Draft,
            name,
            format,
            body,
            dirty: true,
            view_mode: format::default_view_mode(format),
            caret_line: 1,
            caret_col: 1,
            layout: document::default_layout(format),
            look: None,
            scheme,
            font_size: None,
        };
        let id = doc.id.clone();
        self.entries.push(Entry::born_dirty(doc));
        self.active = Some(id.clone());
        self.get(&id).cloned().expect("刚插入")
    }

    pub fn entry_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.doc.id == id)
    }

    /// 改正文：`\r\n` 统一成 `\n`，脏标记由 `saved` 比对自然得出。
    pub fn set_body(&mut self, id: &str, body: String) -> bool {
        match self.entry_mut(id) {
            Some(e) => {
                e.doc.body = document::normalize_newlines(body);
                e.doc.dirty = e.is_dirty();
                true
            }
            None => false,
        }
    }

    /// 标记/清除这次改动是否由 `hold` 摘出后台持久化。
    pub fn set_hold(&mut self, id: &str, hold: bool) -> bool {
        match self.entry_mut(id) {
            Some(e) => {
                e.hold = hold;
                true
            }
            None => false,
        }
    }

    /// 这份文档当前是否处于 `hold`（只进内存、不参与 autosave/草稿）。
    pub fn is_held(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.doc.id == id && e.hold)
    }

    /// 改显示名（云端文档的名字来自服务端，不是由路径推出来的）。
    ///
    /// Rust 侧 `Doc.name` 是**唯一权威**：任何 Session 形响应（`session_get` /
    /// `doc_activate` / `doc_close`）都会整组替换前端的 `state.docs`，名字只写在前端
    /// 对象上会在下一次响应时变回 `document::untitled()` 生成的「未命名-N.ext」。
    pub fn set_name(&mut self, id: &str, name: &str) -> bool {
        match self.entry_mut(id) {
            Some(e) => {
                e.doc.name = name.to_string();
                true
            }
            None => false,
        }
    }

    /// 改文档来源（草稿 / 本地文件 / 云端）。路径切换走 `commit_saved` 的 retarget。
    pub fn set_kind(&mut self, id: &str, kind: DocKind) -> bool {
        match self.entry_mut(id) {
            Some(e) => {
                e.doc.kind = kind;
                true
            }
            None => false,
        }
    }

    pub fn set_caret(&mut self, id: &str, line: u32, col: u32) -> bool {
        match self.entry_mut(id) {
            Some(e) => {
                e.doc.caret_line = line.max(1);
                e.doc.caret_col = col.max(1);
                true
            }
            None => false,
        }
    }

    pub fn set_view_mode(&mut self, id: &str, mode: ViewMode) -> bool {
        match self.entry_mut(id) {
            Some(e) => {
                // 画布型没有分屏：**拒绝**而不是悄悄改成预览 ——
                // 静默改写会把"前端不该显示的控件被调用了"这种 bug 藏起来。
                if crate::format::info(e.doc.format).split_view || mode == ViewMode::Preview {
                    e.doc.view_mode = mode;
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    pub fn set_layout(&mut self, id: &str, layout: String) -> bool {
        match self.entry_mut(id) {
            // 合法布局由**注册表**说了算（DOT 六个、D2 三个、Mermaid 两个）——
            // 这里不再各写一份清单，否则加格式时必然漏一处。
            Some(e) if format::info(e.doc.format).layouts.contains(&layout) => {
                e.doc.layout = Some(layout);
                true
            }
            _ => false,
        }
    }

    /// Mermaid 外观模式（classic / neo / handDrawn / auto），合法性同样由注册表说了算。
    /// `auto` 也照存：前端把它当"不干预"处理，但用户显式选过这一档要记住。
    pub fn set_look(&mut self, id: &str, look: String) -> bool {
        match self.entry_mut(id) {
            Some(e) if format::info(e.doc.format).looks.contains(&look) => {
                e.doc.look = Some(look);
                true
            }
            _ => false,
        }
    }

    /// 文档级图表字号：`None` = 跟随设置，`Some(0)` = 不干预，`Some(n)` = 统一 n px。
    ///
    /// 画布型（drawio / Excalidraw）**拒绝**：那边是逐元素字体，没有"统一字号"这个概念 ——
    /// 与 `set_layout` 的"拒绝而不是静默改写"同一套约定。
    pub fn set_font_size(&mut self, id: &str, size: Option<u16>) -> bool {
        match self.entry_mut(id) {
            Some(e)
                if format::info(e.doc.format).surface == app_ipc::Surface::Text
                    && size.map_or(true, |n| n <= crate::render_opts::MAX_FONT_SIZE) =>
            {
                e.doc.font_size = size;
                true
            }
            _ => false,
        }
    }

    /// 自动配色的色系：`None` = 跟随设置里的默认，`Some("")` = 这份文档明确不上自动色。
    ///
    /// 画布型（drawio / Excalidraw）**拒绝**：那边没有稳定的节点角色，存了也用不上 ——
    /// 与 `set_layout` 的"拒绝而不是静默改写"同一套约定。
    pub fn set_scheme(&mut self, id: &str, scheme: Option<String>) -> bool {
        match self.entry_mut(id) {
            Some(e) => match &scheme {
                None => {
                    e.doc.scheme = None;
                    true
                }
                Some(v) if v.is_empty() || crate::palette::is_known(v) => {
                    e.doc.scheme = Some(v.clone());
                    true
                }
                Some(_) => false,
            },
            _ => false,
        }
    }

    /// 把「按文件记着的渲染选项」恢复进这份文档（打开文件时调）。
    ///
    /// 合法性由 `set_layout` / `set_look` 里的注册表校验把关：不认识的值一律不写进文档
    /// （手改过的 `render-opts.json` 不该把非法值灌进界面）。返回是否有任一项被接受。
    pub fn restore_render_opts(&mut self, id: &str, opts: &crate::render_opts::DocOpts) -> bool {
        let mut applied = false;
        if let Some(l) = opts.layout.clone() {
            applied |= self.set_layout(id, l);
        }
        if let Some(l) = opts.look.clone() {
            applied |= self.set_look(id, l);
        }
        if let Some(s) = opts.scheme.clone() {
            applied |= self.set_scheme(id, Some(s));
        }
        if let Some(n) = opts.font_size {
            applied |= self.set_font_size(id, Some(n));
        }
        applied
    }

    /// 这份文档此刻的渲染选项（要按路径记下来时读它）。
    pub fn render_opts(&self, id: &str) -> Option<crate::render_opts::DocOpts> {
        let d = self.get(id)?;
        Some(crate::render_opts::DocOpts {
            look: d.look.clone(),
            layout: d.layout.clone(),
            scheme: d.scheme.clone(),
            font_size: d.font_size,
        })
    }

    /// 落盘成功后的收口（路径重定向 + 脏标记清除）。
    pub fn commit_saved(&mut self, id: &str, path: Option<&Path>) -> Option<Doc> {
        let e = self.entry_mut(id)?;
        if let Some(p) = path {
            document::retarget(&mut e.doc, p);
        }
        e.mark_saved();
        Some(e.doc.clone())
    }

    /// 从磁盘重读正文（外部改动后选「用磁盘版本」）。
    ///
    /// 读回来即视为干净 —— 因为这正是磁盘上此刻的内容。
    /// 文件没了/读不动就返回 `None`，由调用方如实报错，**不要**悄悄退回旧正文。
    pub fn reload(&mut self, id: &str) -> Option<Doc> {
        let path = self.get(id)?.path.clone()?;
        let body = std::fs::read_to_string(&path).ok()?;
        let e = self.entry_mut(id)?;
        e.doc.body = document::normalize_newlines(body);
        e.mark_saved();
        Some(e.doc.clone())
    }

    pub fn payload(&self) -> SessionPayload {
        SessionPayload {
            docs: self.entries.iter().map(|e| e.doc.clone()).collect(),
            active: self.active.clone(),
        }
    }

    /// 未保存文档数：退出前确认用。
    pub fn dirty_count(&self) -> usize {
        self.entries.iter().filter(|e| e.is_dirty()).count()
    }

    pub fn dirty_ids(&self) -> Vec<String> {
        self.entries.iter().filter(|e| e.is_dirty()).map(|e| e.doc.id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_doc_is_dirty_and_active() {
        let mut s = Session::default();
        let d = s.new_doc(FormatId::Mermaid);
        assert_eq!(s.payload().active.as_deref(), Some(d.id.as_str()));
        assert_eq!(s.dirty_count(), 1, "新文档未落盘，应算脏");
    }

    /// 云端文档的名字必须落在 Session 里：前端任何 Session 形响应都会整组替换
    /// `state.docs`，名字只挂在前端对象上，切一次标签页就变回「未命名-N.ext」。
    #[test]
    fn set_name_survives_payload_and_rejects_unknown_id() {
        let mut s = Session::default();
        let d = s.new_doc(FormatId::Mermaid);
        assert!(d.name.starts_with("未命名-"), "出生名是 untitled：{}", d.name);
        assert!(s.set_name(&d.id, "登录流程.mmd"));
        assert_eq!(s.payload().docs[0].name, "登录流程.mmd");
        assert_eq!(s.get(&d.id).unwrap().name, "登录流程.mmd");
        assert!(!s.set_name("nope", "x"), "不存在的文档要如实返回 false");
    }

    #[test]
    fn dirty_flag_clears_when_body_returns_to_saved_text() {
        let mut s = Session::default();
        let d = s.new_doc(FormatId::Mermaid);
        s.commit_saved(&d.id, None);
        assert_eq!(s.dirty_count(), 0);

        let original = s.get(&d.id).unwrap().body.clone(); // 必须在改动之前取
        s.set_body(&d.id, "flowchart TD\n".into());
        assert_eq!(s.dirty_count(), 1, "改过就是脏");

        // 改回去 —— 布尔标志做不到这一点
        s.set_body(&d.id, original);
        assert_eq!(s.dirty_count(), 0, "正文与已保存一致时应恢复干净");
    }

    #[test]
    fn hold_tracks_the_last_write_and_save_clears_it() {
        let mut s = Session::default();
        let d = s.new_doc(FormatId::Mermaid);
        assert!(!s.is_held(&d.id), "新文档默认不 hold");
        s.set_hold(&d.id, true);
        assert!(s.is_held(&d.id));
        s.set_hold(&d.id, false);
        assert!(!s.is_held(&d.id), "下一次普通写入会清掉 hold");
        s.set_hold(&d.id, true);
        s.commit_saved(&d.id, None);
        assert!(!s.is_held(&d.id), "保存成功后 hold 也必须清掉");
    }

    #[test]
    fn body_normalises_crlf_so_line_numbers_stay_aligned() {
        let mut s = Session::default();
        let d = s.new_doc(FormatId::Mermaid);
        s.set_body(&d.id, "a\r\nb\r\n".into());
        assert_eq!(s.get(&d.id).unwrap().body, "a\nb\n");
    }

    #[test]
    fn close_falls_back_to_previous_tab_and_clears_when_last() {
        let mut s = Session::default();
        let a = s.new_doc(FormatId::Mermaid);
        let b = s.new_doc(FormatId::Dot);
        let c = s.new_doc(FormatId::Dot);
        assert!(s.close(&c.id));
        assert_eq!(s.payload().active.as_deref(), Some(b.id.as_str()), "关活动页落到前一个");
        assert!(s.close(&b.id));
        assert_eq!(s.payload().active.as_deref(), Some(a.id.as_str()));
        assert!(s.close(&a.id));
        assert!(s.payload().active.is_none(), "关掉最后一个后没有活动页");
    }

    #[test]
    fn canvas_formats_reject_split_view() {
        let mut s = Session::default();
        let d = s.new_doc(FormatId::Drawio);
        assert!(!s.set_view_mode(&d.id, ViewMode::Split), "画布型不接受分屏，且要明确拒绝");
        assert_eq!(s.get(&d.id).unwrap().view_mode, ViewMode::Preview, "拒绝后取值不变");
        assert!(s.set_view_mode(&d.id, ViewMode::Preview), "预览是画布型唯一合法值");
    }

    #[test]
    fn layout_is_limited_to_formats_that_declare_one() {
        let mut s = Session::default();
        let dot = s.new_doc(FormatId::Dot);
        let mmd = s.new_doc(FormatId::Mermaid);
        let d2 = s.new_doc(FormatId::D2);

        assert_eq!(s.get(&dot.id).unwrap().layout.as_deref(), Some("dot"), "DOT 出生即带默认布局");
        assert_eq!(s.get(&d2.id).unwrap().layout.as_deref(), Some("dagre"), "D2 默认布局是快的那个");
        // Mermaid 现在也有布局清单（elk 离线包 / dagre 内建），出生即带默认的 elk
        assert_eq!(s.get(&mmd.id).unwrap().layout.as_deref(), Some("elk"));
        assert_eq!(s.get(&mmd.id).unwrap().look, None, "外观出生不带，走设置/内建默认");

        assert!(s.set_layout(&dot.id, "neato".into()));
        assert_eq!(s.get(&dot.id).unwrap().layout.as_deref(), Some("neato"));
        assert!(s.set_layout(&d2.id, "tala".into()));
        assert!(!s.set_layout(&d2.id, "neato".into()), "D2 没有 neato，未知布局应拒绝");
        assert!(!s.set_layout(&dot.id, "nope".into()), "未知布局应拒绝");
        assert!(!s.set_layout(&mmd.id, "dot".into()), "Mermaid 只接注册表里的两个布局");
        assert!(s.set_layout(&mmd.id, "elk".into()));
        assert!(!s.set_look(&mmd.id, "sketch".into()), "未知外观应拒绝");
        assert!(s.set_look(&mmd.id, "handDrawn".into()));
        assert_eq!(s.get(&mmd.id).unwrap().look.as_deref(), Some("handDrawn"));
        assert!(!s.set_look(&dot.id, "neo".into()), "DOT 没有外观模式，不接");
    }

    #[test]
    fn opening_same_path_twice_activates_instead_of_duplicating() {
        let dir = std::env::temp_dir().join("diagramon-session-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("dup.mmd");
        std::fs::write(&p, "flowchart TD\n").unwrap();
        let path = p.to_string_lossy().to_string();

        let mut s = Session::default();
        let (opened, failed) = s.open_paths(&[path.clone()]);
        assert_eq!(opened.len(), 1);
        assert!(failed.is_empty());
        let (again, _) = s.open_paths(&[path]);
        assert_eq!(again, opened, "第二次打开应复用同一个文档 id");
        assert_eq!(s.payload().docs.len(), 1);
    }

    #[test]
    fn unreadable_path_reports_failure_without_panicking() {
        let mut s = Session::default();
        let (opened, failed) = s.open_paths(&["E:/definitely/not/here.mmd".into()]);
        assert!(opened.is_empty());
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn id_by_path_matches_across_slash_styles() {
        let dir = std::env::temp_dir().join("diagramon-session-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("lookup.mmd");
        std::fs::write(&p, "flowchart TD\n").unwrap();
        let mut s = Session::default();
        let (opened, _) = s.open_paths(&[p.to_string_lossy().to_string()]);
        let id = &opened[0];

        let windows_style = p.to_string_lossy().replace('/', "\\");
        assert_eq!(s.id_by_path(&windows_style).as_deref(), Some(id.as_str()));
        assert_eq!(s.id_by_path("E:/nope.mmd"), None);
    }

    #[test]
    fn adopted_draft_comes_back_dirty_and_keeps_its_name() {
        let mut s = Session::default();
        let d = s.adopt_draft(
            "untitled-7".into(),
            "未命名-7.mmd".into(),
            FormatId::Mermaid,
            "flowchart TD\r\n    A-->B\r\n".into(),
        );
        assert_eq!(d.id, "untitled-7");
        assert_eq!(d.name, "未命名-7.mmd");
        assert!(d.dirty, "恢复回来的文档确实还没落盘");
        assert_eq!(d.body, "flowchart TD\n    A-->B\n", "换行要归一");
        assert_eq!(s.payload().active.as_deref(), Some("untitled-7"));
        assert_eq!(s.dirty_count(), 1);
    }

    #[test]
    fn adopted_draft_restores_the_palette_from_its_body_block() {
        let body = "flowchart TD\n    A-->B\n%% dgm-palette:begin id=lotus（Diagramon 自动配色 · 藕紫 · 亮色）\n%% dgm-palette:end\n";
        let mut s = Session::default();
        let d = s.adopt_draft("untitled-8".into(), "未命名-8.mmd".into(), FormatId::Mermaid, body.into());
        assert_eq!(d.scheme.as_deref(), Some("lotus"), "恢复草稿要认回正文块里的色系");
    }

    #[test]
    fn new_doc_after_adopting_does_not_collide_with_recovered_id() {
        let mut s = Session::default();
        s.adopt_draft("untitled-9".into(), "n.mmd".into(), FormatId::Mermaid, "a\n".into());
        let fresh = s.new_doc(FormatId::Mermaid);
        assert_eq!(fresh.id, "untitled-10", "编号要跳过已恢复的号，否则 id 会撞");
    }

    #[test]
    fn render_opts_restore_accepts_only_registry_values() {
        let dir = std::env::temp_dir().join("diagramon-session-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("opts.mmd");
        std::fs::write(&p, "flowchart TD\n").unwrap();

        let mut s = Session::default();
        let (opened, _) = s.open_paths(&[p.to_string_lossy().to_string()]);
        let id = opened[0].clone();
        assert_eq!(s.get(&id).unwrap().layout.as_deref(), Some("elk"), "刚打开是注册表默认");
        assert_eq!(s.render_opts(&id), Some(crate::render_opts::DocOpts { layout: Some("elk".into()), ..Default::default() }));

        let remembered =
            crate::render_opts::DocOpts { look: Some("handDrawn".into()), layout: Some("dagre".into()), ..Default::default() };
        assert!(s.restore_render_opts(&id, &remembered), "两项都合法，应被接受");
        let d = s.get(&id).unwrap();
        assert_eq!(d.look.as_deref(), Some("handDrawn"));
        assert_eq!(d.layout.as_deref(), Some("dagre"));
        assert_eq!(s.render_opts(&id), Some(remembered.clone()));

        // 磁盘上被手改过的值：不进文档（注册表是唯一真源），现值保持不变
        let bad = crate::render_opts::DocOpts { look: Some("sketch".into()), layout: Some("neato".into()), ..Default::default() };
        assert!(!s.restore_render_opts(&id, &bad));
        let d = s.get(&id).unwrap();
        assert_eq!(d.look.as_deref(), Some("handDrawn"));
        assert_eq!(d.layout.as_deref(), Some("dagre"));
        assert!(!s.restore_render_opts("no-such-doc", &remembered), "文档不存在时不该谎报成功");
    }

    #[test]
    fn font_size_is_doc_level_and_restored_per_file() {
        let dir = std::env::temp_dir().join("diagramon-session-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("font.mmd");
        std::fs::write(&p, "flowchart TD\n").unwrap();

        let mut s = Session::default();
        let (opened, _) = s.open_paths(&[p.to_string_lossy().to_string()]);
        let id = opened[0].clone();
        assert_eq!(s.get(&id).unwrap().font_size, None, "刚打开是跟随设置");

        assert!(s.set_font_size(&id, Some(0)));
        assert_eq!(s.get(&id).unwrap().font_size, Some(0), "0 = 不干预，也要记住");
        assert!(s.set_font_size(&id, Some(24)));
        assert_eq!(s.render_opts(&id).unwrap().font_size, Some(24));

        assert!(!s.set_font_size(&id, Some(crate::render_opts::MAX_FONT_SIZE + 1)), "超上限要拒绝");
        assert_eq!(s.get(&id).unwrap().font_size, Some(24), "拒绝时不能改现值");

        let restored = crate::render_opts::DocOpts { font_size: Some(18), ..Default::default() };
        assert!(s.restore_render_opts(&id, &restored));
        assert_eq!(s.get(&id).unwrap().font_size, Some(18));

        let canvas = s.new_doc(FormatId::Drawio);
        assert!(!s.set_font_size(&canvas.id, Some(16)), "画布型没有统一字号");
    }

    #[test]
    fn reload_picks_up_external_edit_and_clears_dirty() {
        let dir = std::env::temp_dir().join("diagramon-session-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("reload.mmd");
        std::fs::write(&p, "flowchart TD\n").unwrap();

        let mut s = Session::default();
        let (opened, _) = s.open_paths(&[p.to_string_lossy().to_string()]);
        let id = opened[0].clone();
        s.set_body(&id, "flowchart TD\n    A-->B\n".into());
        assert_eq!(s.dirty_count(), 1);

        // 外部把文件改了
        std::fs::write(&p, "flowchart LR\n    X-->Y\n").unwrap();
        let d = s.reload(&id).expect("读得到");
        assert_eq!(d.body, "flowchart LR\n    X-->Y\n", "应采用磁盘版本");
        assert_eq!(s.dirty_count(), 0, "与磁盘一致就算干净");
    }

    #[test]
    fn reload_of_missing_file_reports_none_instead_of_lying() {
        let dir = std::env::temp_dir().join("diagramon-session-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("gone.mmd");
        std::fs::write(&p, "flowchart TD\n").unwrap();
        let mut s = Session::default();
        let (opened, _) = s.open_paths(&[p.to_string_lossy().to_string()]);
        std::fs::remove_file(&p).unwrap();
        assert!(s.reload(&opened[0]).is_none(), "文件没了就该返回 None，不能假装成功");
        assert!(s.reload("nope").is_none());
    }
}
