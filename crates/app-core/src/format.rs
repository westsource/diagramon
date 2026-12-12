//! 格式注册表 —— **单一真源**。
//!
//! 前端不维护第二份清单：`app_info` 命令把这里的内容整体发给 UI，
//! 于是"能不能分屏""能不能 AI 直出""能转成什么"全部由这一处决定。

use app_ipc::{FormatId, FormatInfo, Surface, ViewMode};

/// DOT 的六种布局引擎。切换走增量更新，不重载 WASM。
pub const DOT_LAYOUTS: [&str; 6] = ["dot", "neato", "fdp", "sfdp", "twopi", "circo"];

/// D2 的三种布局引擎。都跑在 D2 自己的 wasm 里；`tala` 实测首次编译约 5.6s（如实在 UI 里标注）。
pub const D2_LAYOUTS: [&str; 3] = ["dagre", "elk", "tala"];

/// Mermaid 的两种布局引擎：`dagre` 内建；`elk` 走随包离线 bundle
/// （@mermaid-js/layout-elk，前端经 `mermaid.registerLayoutLoaders` 注册后才可用）。
///
/// **顺序即默认**（`document::default_layout` 取第一个）：3.11.3 起 Mermaid 默认用
/// `elk` —— 分层布局的走线更整齐，用户报的"默认图太乱"就是这个。dagre 仍可随时切回；
/// 显式选过的文件按 `render-opts.json` 记住的选择走。
pub const MERMAID_LAYOUTS: [&str; 2] = ["elk", "dagre"];

/// Mermaid 的外观模式（mermaid 12 的 `look` 配置）。`auto` = 不干预
/// （Mermaid 内建默认：流程图为 neo + redux-color 主题）。
pub const MERMAID_LOOKS: [&str; 4] = ["auto", "classic", "neo", "handDrawn"];

/// 首行关键词：泳道图的头部（Mermaid 12.2 里仍是 beta 图类型 `swimlane`）。
pub const MERMAID_SWIMLANE_HEADER: &str = "swimlane-beta";

/// Mermaid 正文的**首个有效头部关键字**（小写）；跳过 front matter（`---…---`）、
/// `%%{init}%%` 指令（可跨行）与 `%%` 注释。这三样都可能排在头部之前，直接取第一行会漏判。
pub(crate) fn mermaid_header_keyword(body: &str) -> Option<String> {
    let mut front_matter = false;
    let mut seen_content = false;
    let mut directive = false;

    for raw in body.lines() {
        let line = raw.trim_start_matches('\u{feff}').trim();
        if directive {
            if line.contains("}%%") {
                directive = false;
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if front_matter {
            if line == "---" {
                front_matter = false;
            }
            continue;
        }
        if !seen_content && line == "---" {
            front_matter = true;
            seen_content = true;
            continue;
        }
        if line.starts_with("%%{") {
            // 指令行也算"已经出现过内容"：front matter 只能在文件最开头。
            seen_content = true;
            if !line.contains("}%%") {
                directive = true;
            }
            continue;
        }
        if line.starts_with("%%") {
            seen_content = true;
            continue;
        }
        return line.split_whitespace().next().map(|kw| kw.to_ascii_lowercase());
    }
    None
}

/// 这份 Mermaid 源码是不是**泳道图**（`swimlane-beta` 头部）。
///
/// 泳道图与 flowchart 共用解析器，但**布局是它自己的**（`swimlane.layout = "swimlane"`）：
/// 顶层 `subgraph` 就是一条泳道。前端若照旧把顶层 `layout: "elk"` 传进
/// `mermaid.initialize`，会把泳道压回普通流程图（实测：2 条泳道 → 0 条）。
pub fn mermaid_is_swimlane(body: &str) -> bool {
    mermaid_header_keyword(body).is_some_and(|kw| kw == MERMAID_SWIMLANE_HEADER)
}

/// 这份 Mermaid 源码是不是**架构图**（`architecture-beta` 头部）。
///
/// 架构图有自己的 fcose 力导向布局，**顶层 `layout` 对它无效** —— 实测同一份源码
/// 传 `elk` / `dagre` / 不传 `layout`，节点坐标完全一致。与泳道图、脑图同理，
/// 前端不该给这类文档提供"布局引擎"这个开关。
pub fn mermaid_is_architecture(body: &str) -> bool {
    mermaid_header_keyword(body).is_some_and(|kw| kw == "architecture-beta")
}

/// 按**正文内容**推断格式（打开文件时给"自动选择引擎"用）。
///
/// 只认**确证的头部/包裹**，认不出返回 `None`（调用方保留扩展名的判断，绝不猜）：
/// * PlantUML：`@start…` 包裹（@startuml/@startjson/@startgantt… 全族）；
/// * drawio：`<mxfile` / `<mxGraphModel`（允许前置 `<?xml` 声明与空白）；
/// * Excalidraw：JSON 且带 `"type": "excalidraw"`；
/// * DOT：`(strict )?(di)graph` 开头（DOT 的固定头部）；
/// * Mermaid：首个有效头部关键字在注册图种清单里（复用泳道/架构那套跳过规则）。
///
/// D2 **没有确证头部**（`direction:` 可省、`a -> b` 与 PlantUML 时序消息同形），
/// 刻意不猜 —— 认不出时由扩展名兜底，这正是"只报能确证的"同一约束。
pub fn sniff(body: &str) -> Option<FormatId> {
    let text = body.trim_start_matches('\u{feff}');
    let head = text.trim_start();
    if head.starts_with("@start") {
        return Some(FormatId::PlantUml);
    }
    let xml_head = head.strip_prefix("<?xml").map(|rest| {
        // 跳过 XML 声明到 `?>` 之后
        rest.find("?>").map(|at| rest[at + 2..].trim_start()).unwrap_or(rest)
    }).unwrap_or(head);
    if xml_head.starts_with("<mxfile") || xml_head.starts_with("<mxGraphModel") {
        return Some(FormatId::Drawio);
    }
    if head.starts_with('{') && head.contains("\"type\"") && head.contains("\"excalidraw\"") {
        return Some(FormatId::Excalidraw);
    }
    // Mermaid 的首个有效头部关键字（跳过 front matter / init 指令 / 注释）。
    // 先算它：`graph` 一词 DOT 与 Mermaid 共用，要看方向参数才能分清（见下）。
    let kw = mermaid_header_keyword(text);
    let first_word = head.split_whitespace().next().unwrap_or("");
    let dot_head = if first_word.eq_ignore_ascii_case("strict") {
        head.split_whitespace().nth(1).unwrap_or("")
    } else {
        first_word
    };
    if dot_head.eq_ignore_ascii_case("digraph") {
        return Some(FormatId::Dot);
    }
    if dot_head.eq_ignore_ascii_case("graph") {
        // `graph {` / `graph 名 {` 是 DOT；`graph LR` / `graph TD` 是 Mermaid。
        // 分不清（裸 `graph`）时不猜，返回 None 由扩展名兜底。
        let rest = head[dot_head.len()..].trim_start();
        let next = rest.split_whitespace().next().unwrap_or("");
        const MERMAID_DIRS: &[&str] = &["lr", "rl", "td", "tb", "bt"];
        if MERMAID_DIRS.contains(&next.to_ascii_lowercase().as_str()) {
            return Some(FormatId::Mermaid);
        }
        if rest.starts_with('{') || (!next.is_empty() && rest.contains('{')) {
            return Some(FormatId::Dot);
        }
        return None;
    }
    if let Some(kw) = kw {
        const MERMAID_HEADERS: &[&str] = &[
            "flowchart", "swimlane-beta", "architecture-beta", "mindmap",
            "sequencediagram", "classdiagram", "statediagram", "statediagram-v2",
            "erdiagram", "gantt", "pie", "journey", "gitgraph", "timeline",
            "quadrantchart", "xychart-beta", "block-beta", "c4context", "c4container",
            "c4component", "c4dynamic", "c4deployment", "requirementdiagram", "kanban",
            "sankey-beta", "packet-beta", "radar-beta", "treeview-beta", "treemap-beta",
            "venn-beta", "cynefin-beta", "ishikawa-beta", "wardley-beta", "usecase", "info",
        ];
        if MERMAID_HEADERS.contains(&kw.as_str()) {
            return Some(FormatId::Mermaid);
        }
    }
    None
}

const MERMAID_BODY: &str = "flowchart TD\n    A([开始]) --> B[第一步]\n    B --> C{判断}\n    C -- 是 --> D([结束])\n    C -- 否 --> B\n";

const DOT_BODY: &str = "digraph G {\n    rankdir=LR;\n    node [shape=box, style=\"rounded,filled\"];\n    A -> B -> C;\n}\n";

/// D2 的默认正文：**已实测能被渲染器接受的**中文示例（别自创语法 —— D2 的语法很挑）。
const D2_BODY: &str = "direction: right\n前端应用 -> 网关: HTTPS 请求\n网关 -> 用户服务: 令牌校验\n用户服务 -> 数据库: SELECT users\n";

/// PlantUML 的默认正文：**spike 实测能被 @plantuml/core 1.2026.10 渲染的**中文类图
/// （继承 + 组合，走 Graphviz WASM 布局；见 tools/dev/plantuml_spike.py）。
const PLANTUML_BODY: &str = "@startuml\nclass 动物 {\n  +名字: String\n  +发声()\n}\nclass 狗 {\n  +吠叫()\n}\n动物 <|-- 狗\n@enduml\n";

const DRAWIO_BODY: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mxfile host=\"Diagramon\">\n  <diagram name=\"Page-1\" id=\"p1\">\n    <mxGraphModel dx=\"800\" dy=\"600\" grid=\"1\" page=\"1\">\n      <root>\n        <mxCell id=\"0\" />\n        <mxCell id=\"1\" parent=\"0\" />\n      </root>\n    </mxGraphModel>\n  </diagram>\n</mxfile>\n";

const EXCALIDRAW_BODY: &str = "{\n  \"type\": \"excalidraw\",\n  \"version\": 2,\n  \"source\": \"https://diagramon.app\",\n  \"elements\": [],\n  \"appState\": { \"viewBackgroundColor\": \"#ffffff\" }\n}\n";

/// 六种格式的能力位。顺序即 UI 显示顺序：**Mermaid**、drawio、Excalidraw、DOT、D2、PlantUML ——
/// 「新建」对话框、标签条「转换」下拉、「转换能力一览」（方向清单与矩阵）、命令面板
/// 都直接吃这一份顺序，**别在前端再排第二次**（浏览器原型的 mock 除外，它没有 Rust）。
pub fn registry() -> Vec<FormatInfo> {
    vec![
        // **Mermaid 排第一**（2026-11-04 按产品要求调整）：它是本应用的旗舰格式
        // （AI 直出、转换的通用源、默认文本型），也是「新建」里最常选的那个 ——
        // 注册表顺序就是 UI 顺序（新建对话框 / 转换下拉 / 转换能力一览 / 矩阵），
        // 所以改这里一处，四处一起变。
        FormatInfo {
            id: FormatId::Mermaid,
            name: "Mermaid".into(),
            short: "Mmd".into(),
            exts: vec![".mmd".into(), ".mermaid".into()],
            surface: Surface::Text,
            split_view: true,
            ai: true,
            // 转换的唯一通用源格式：其余四种都是它的目标
            convert_to: vec![
                FormatId::Drawio,
                FormatId::Excalidraw,
                FormatId::Dot,
                // Mermaid flowchart → D2 由 Rust 侧的 Mermaid 解析器完成（flowchart 子集）
                FormatId::D2,
            ],
            layouts: MERMAID_LAYOUTS.iter().map(|s| (*s).to_string()).collect(),
            looks: MERMAID_LOOKS.iter().map(|s| (*s).to_string()).collect(),
            note_zh: "文本图表，支持源码 / 分屏 / 预览三态".into(),
            note_en: "Text-based: source / split / preview".into(),
            default_body: MERMAID_BODY.into(),
        },
        FormatInfo {
            id: FormatId::Drawio,
            name: "drawio".into(),
            short: "Drw".into(),
            exts: vec![".drawio".into()],
            surface: Surface::Canvas,
            split_view: false,
            ai: false,
            // D2 / Excalidraw 都不作为转换源：D2 的出口是 drawio（见 D2 那条），
            // 画布型则要先把内容导回文本或 Mermaid
            convert_to: vec![],
            layouts: vec![],
            looks: vec![],
            note_zh: "画布即编辑器；文件仍是可 diff 的 mxfile XML".into(),
            note_en: "The canvas is the editor; the file is still a diffable mxfile XML".into(),
            default_body: DRAWIO_BODY.into(),
        },
        FormatInfo {
            id: FormatId::Excalidraw,
            name: "Excalidraw".into(),
            short: "Exc".into(),
            exts: vec![".excalidraw".into()],
            surface: Surface::Canvas,
            split_view: false,
            ai: false,
            convert_to: vec![],
            layouts: vec![],
            looks: vec![],
            note_zh: "手绘风画布；文件是场景 JSON".into(),
            note_en: "Hand-drawn canvas; the file is scene JSON".into(),
            default_body: EXCALIDRAW_BODY.into(),
        },
        FormatInfo {
            id: FormatId::Dot,
            name: "Graphviz DOT".into(),
            short: "DOT".into(),
            exts: vec![".dot".into(), ".gv".into()],
            surface: Surface::Text,
            split_view: true,
            ai: true,
            // DOT → Mermaid 只在 flowchart 子集内可行，列为实验方向（转换中心会标出来）
            convert_to: vec![FormatId::Mermaid],
            layouts: DOT_LAYOUTS.iter().map(|s| (*s).to_string()).collect(),
            looks: vec![],
            note_zh: "文本图表，支持源码 / 分屏 / 预览三态，六种布局引擎".into(),
            note_en: "Text-based: source / split / preview, six layout engines".into(),
            default_body: DOT_BODY.into(),
        },
        FormatInfo {
            id: FormatId::D2,
            name: "D2".into(),
            short: "D2".into(),
            exts: vec![".d2".into()],
            surface: Surface::Text,
            split_view: true,
            ai: true,
            // 唯一出口是 drawio（compile() 给的是绝对几何，转 mxGraph 能保几何、可继续手改）。
            // D2 → Mermaid / DOT 明确不做：D2 是那两者的超集，反向压缩每个特性都要单独决定丢什么。
            convert_to: vec![FormatId::Drawio],
            layouts: D2_LAYOUTS.iter().map(|s| (*s).to_string()).collect(),
            looks: vec![],
            note_zh: "文本图表，支持源码 / 分屏 / 预览三态；三种布局引擎（tala 较慢）".into(),
            note_en: "Text-based: source / split / preview, three layout engines (tala is slower)".into(),
            default_body: D2_BODY.into(),
        },
        FormatInfo {
            id: FormatId::PlantUml,
            name: "PlantUML".into(),
            short: "Pml".into(),
            exts: vec![".puml".into(), ".plantuml".into(), ".iuml".into()],
            surface: Surface::Text,
            split_view: true,
            ai: true,
            // 第一版不做转换：PlantUML → Mermaid 只有 class/sequence 子集可行，
            // 每个图型都要单独决定丢什么（参照 DOT → Mermaid 的实验方向标注），后续单独立项。
            convert_to: vec![],
            // 布局引擎是源码内 pragma（!pragma layout），不是外部开关 —— 同 architecture-beta 的哲学
            layouts: vec![],
            looks: vec![],
            note_zh: "文本 UML，支持源码 / 分屏 / 预览三态；类 / 时序 / 用例 / 活动等全图型".into(),
            note_en: "Text UML: source / split / preview; class, sequence, use-case, activity and more".into(),
            default_body: PLANTUML_BODY.into(),
        },
    ]
}

/// 取某个格式的能力位。
pub fn info(id: FormatId) -> FormatInfo {
    registry()
        .into_iter()
        .find(|f| f.id == id)
        .expect("registry() 覆盖全部六种格式")
}

/// 新建文档时的默认正文。
pub fn default_body(id: FormatId) -> String {
    info(id).default_body
}

/// 该格式打开时用的默认视图模式：画布型恒为「仅预览」（画布即编辑器）。
pub fn default_view_mode(id: FormatId) -> ViewMode {
    if info(id).split_view {
        ViewMode::Split
    } else {
        ViewMode::Preview
    }
}

/// 该格式可以转换到的目标（不可用方向由前端转换中心列出并给理由）。
pub fn convert_targets(id: FormatId) -> Vec<FormatId> {
    info(id).convert_to
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 泳道检测要穿过 front matter / 多行指令 / 注释 —— 这三样都可能排在头部前面，
    /// 只看第一行会把真实的泳道文档判成普通 flowchart（后果是泳道渲染不出来）。
    #[test]
    fn swimlane_detection_skips_front_matter_directives_and_comments() {
        assert!(mermaid_is_swimlane("swimlane-beta LR\n  subgraph A\n    x[a]\n  end\n"));
        assert!(mermaid_is_swimlane("swimlane-beta\n  subgraph A\n    x[a]\n  end\n"));
        assert!(mermaid_is_swimlane(
            "---\nconfig:\n  theme: default\n  look: classic\n---\nswimlane-beta LR\n  subgraph A\n    x[a]\n  end\n"
        ));
        assert!(mermaid_is_swimlane("%% 说明\n%%{init: {'theme': 'dark'}}%%\nswimlane-beta TB\n"));
        assert!(mermaid_is_swimlane(
            "%%{init: {\n  'theme': 'dark'\n}}%%\nswimlane-beta TB\n  subgraph A\n    x[a]\n  end\n"
        ));
        // 普通流程图、以及只是**标签里**出现这个词的流程图都不算
        assert!(!mermaid_is_swimlane("flowchart TD\n  A[swimlane-beta] --> B\n"));
        assert!(!mermaid_is_swimlane("graph LR\n  A --> B\n"));
        assert!(!mermaid_is_swimlane(""));
        assert!(!mermaid_is_swimlane("%% 只有注释\n"));
    }

    /// 默认正文不能被误判成泳道（否则新建 Mermaid 文档就没了布局控件）。
    #[test]
    fn default_mermaid_body_is_not_swimlane() {
        assert!(!mermaid_is_swimlane(MERMAID_BODY));
    }

    /// 架构图（`architecture-beta`）与泳道图同一套头部跳过规则；普通流程图里只是
    /// **标签里**出现这个词不算。
    #[test]
    fn architecture_detection_skips_front_matter_directives_and_comments() {
        assert!(mermaid_is_architecture("architecture-beta\n  service db(database)[DB]\n"));
        assert!(mermaid_is_architecture(
            "---\ntitle: Arch\n---\n%% 说明\narchitecture-beta\n  service db(database)[DB]\n"
        ));
        assert!(mermaid_is_architecture("%%{init: {'theme': 'dark'}}%%\narchitecture-beta\n"));
        assert!(!mermaid_is_architecture("flowchart TD\n  A[architecture-beta] --> B\n"));
        assert!(!mermaid_is_architecture("graph LR\n  A --> B\n"));
        assert!(!mermaid_is_architecture(""));
        assert!(!mermaid_is_architecture("%% 只有注释\n"));
    }

    #[test]
    fn registry_covers_every_format_exactly_once() {
        let r = registry();
        assert_eq!(r.len(), 6);
        for id in [FormatId::Mermaid, FormatId::Dot, FormatId::D2, FormatId::Drawio, FormatId::Excalidraw, FormatId::PlantUml] {
            assert_eq!(r.iter().filter(|f| f.id == id).count(), 1, "{id:?} 出现次数不为 1");
        }
    }

    /// 显示顺序是产品决定的：**Mermaid**、drawio、Excalidraw、DOT、D2、PlantUML。
    /// 「新建」对话框、「转换」下拉、「转换能力一览」的方向清单与矩阵都吃这个顺序 ——
    /// 前端不再排第二次，所以这里一旦被改动，四处会一起变（这是有意的）。
    /// Mermaid 排第一是 2026-11-04 的产品要求（新建时最常选它）。
    #[test]
    fn registry_order_is_the_ui_order() {
        let order: Vec<FormatId> = registry().iter().map(|f| f.id).collect();
        assert_eq!(
            order,
            vec![FormatId::Mermaid, FormatId::Drawio, FormatId::Excalidraw, FormatId::Dot, FormatId::D2, FormatId::PlantUml]
        );
    }

    #[test]
    fn canvas_formats_have_no_split_view_and_no_direct_ai() {
        for id in [FormatId::Drawio, FormatId::Excalidraw] {
            let f = info(id);
            assert!(!f.split_view, "{id:?} 是画布型，不应有分屏");
            assert!(!f.ai, "{id:?} 的 AI 产出应经 Mermaid 转换，不应声称 AI 直出");
            assert_eq!(default_view_mode(id), ViewMode::Preview);
        }
    }

    /// 转换源只有两个：Mermaid（通用源，四个出口）与 D2（唯一出口是 drawio，保几何）。
    #[test]
    fn only_mermaid_and_d2_are_conversion_sources() {
        assert_eq!(convert_targets(FormatId::Mermaid).len(), 4);
        assert_eq!(convert_targets(FormatId::D2), vec![FormatId::Drawio]);
        for id in [FormatId::Drawio, FormatId::Excalidraw, FormatId::PlantUml] {
            assert!(convert_targets(id).is_empty(), "{id:?} 不应作为转换源");
        }
        // 反向（D2 → Mermaid / DOT）明确不做：D2 是那两者的超集
        assert!(!convert_targets(FormatId::D2).contains(&FormatId::Mermaid));
    }

    #[test]
    fn dot_exposes_six_layouts_and_others_do_not() {
        assert_eq!(info(FormatId::Dot).layouts.len(), 6);
        let d2 = info(FormatId::D2);
        assert_eq!(d2.layouts, vec!["dagre", "elk", "tala"], "D2 的布局清单要如实照抄实测");
        assert_eq!(d2.layouts[0], "dagre", "默认布局必须是快的那个（tala 实测 5.6s）");
        // Mermaid：elk（离线 bundle）+ dagre 内建，**默认 elk**；外观模式四档，其余格式没有
        assert_eq!(info(FormatId::Mermaid).layouts, vec!["elk", "dagre"]);
        assert_eq!(info(FormatId::Mermaid).layouts[0], "elk", "3.11.3 起 Mermaid 默认 ELK 布局");
        assert_eq!(
            info(FormatId::Mermaid).looks,
            vec!["auto", "classic", "neo", "handDrawn"]
        );
        for id in [FormatId::Dot, FormatId::D2, FormatId::Drawio, FormatId::Excalidraw, FormatId::PlantUml] {
            assert!(info(id).looks.is_empty(), "{id:?} 不应有外观模式");
        }
    }

    /// 文本型的四种格式都要有可渲染的默认正文（新建出来不能是空预览 + 报错面板）。
    #[test]
    fn text_formats_ship_a_default_body() {
        for id in [FormatId::Mermaid, FormatId::Dot, FormatId::D2, FormatId::PlantUml] {
            let f = info(id);
            assert_eq!(f.surface, Surface::Text);
            assert!(f.split_view && f.ai, "{id:?} 是文本型，应有分屏与 AI 直出");
            assert!(!f.default_body.trim().is_empty(), "{id:?} 缺默认正文");
        }
    }

    #[test]
    fn extension_routing_matches_registry() {
        for f in registry() {
            for ext in &f.exts {
                assert_eq!(FormatId::from_ext(ext), f.id, "{ext} 应路由到 {:?}", f.id);
            }
        }
        // 未知扩展名回退 Mermaid（不报错）
        assert_eq!(FormatId::from_ext(".nope"), FormatId::Mermaid);
        assert_eq!(FormatId::from_ext(""), FormatId::Mermaid);
    }

    #[test]
    fn sniff_recognizes_confirmed_headers() {
        assert_eq!(sniff("@startuml\nA -> B: hi\n@enduml"), Some(FormatId::PlantUml));
        assert_eq!(sniff("@startjson\n{}\n@endjson"), Some(FormatId::PlantUml));
        assert_eq!(sniff("  \n@startuml\nclass A\n@enduml"), Some(FormatId::PlantUml), "前置空白不影响");
        assert_eq!(sniff(DRAWIO_BODY), Some(FormatId::Drawio));
        assert_eq!(sniff("<mxGraphModel><root/></mxGraphModel>"), Some(FormatId::Drawio));
        assert_eq!(sniff(EXCALIDRAW_BODY), Some(FormatId::Excalidraw));
        assert_eq!(sniff(DOT_BODY), Some(FormatId::Dot));
        assert_eq!(sniff("strict digraph G { a -> b }"), Some(FormatId::Dot));
        assert_eq!(sniff("graph G { a -- b }"), Some(FormatId::Dot));
        assert_eq!(sniff(MERMAID_BODY), Some(FormatId::Mermaid));
        assert_eq!(sniff("graph LR\n A-->B"), Some(FormatId::Mermaid), "graph + 方向是 Mermaid");
        assert_eq!(sniff("%% 注释\nsequenceDiagram\n A->>B: hi"), Some(FormatId::Mermaid));
        assert_eq!(sniff("---\ntitle: x\n---\nflowchart TD\n A-->B"), Some(FormatId::Mermaid), "front matter 跳过");
        assert_eq!(sniff(PLANTUML_BODY), Some(FormatId::PlantUml));
    }

    #[test]
    fn sniff_never_guesses_without_a_confirmed_header() {
        // D2 没有确证头部：不猜（由扩展名兜底）
        assert_eq!(sniff(D2_BODY), None);
        assert_eq!(sniff("a -> b\nb -> c"), None);
        assert_eq!(sniff(""), None);
        assert_eq!(sniff("随便一段文字"), None);
        // 裸 graph 分不清 DOT/Mermaid：不猜
        assert_eq!(sniff("graph"), None);
        // 只是标签里出现关键字不算
        assert_eq!(sniff("A[flowchart] --> B"), None);
    }

    /// 每种格式的默认正文都必须能被自己认出来（新建→保存→重开不漂格式）。
    #[test]
    fn sniff_round_trips_every_default_body() {
        for f in registry() {
            if f.id == FormatId::D2 {
                continue; // D2 无确证头部，见 sniff_never_guesses
            }
            assert_eq!(sniff(&f.default_body), Some(f.id), "{:?} 的默认正文应被认出自己", f.id);
        }
    }
}
