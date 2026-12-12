//! 当前行所在作用域：Mermaid 的 `subgraph` / DOT 的 `cluster`。
//!
//! 这是面包屑被删掉之后**唯一不重复的一条信息**（文件路径在标题栏、层级在侧栏），
//! 因此挪到状态栏的行列号旁边显示（见 design/ui-proto/index.html §2）。

use app_ipc::FormatId;

/// 返回光标行所处的作用域名；不在任何 subgraph/cluster 里时返回空串。
///
/// 语义是「包含这一行的最内层作用域」，两条边界都对使用者有利：
/// * 光标停在 `subgraph` 那一行 ⇒ 已经算在该作用域内（不会刚写完就显示空）；
/// * 光标停在 `end` 那一行 ⇒ **仍算在内**（收尾行属于这个块），
///   否则从块内往下挪一行，状态栏的作用域会闪一下消失。
/// 也就是说：光标行上的 `end` 不参与弹栈。
pub fn current_scope(format: FormatId, body: &str, line: u32) -> String {
    if !matches!(format, FormatId::Mermaid | FormatId::Dot | FormatId::D2 | FormatId::PlantUml) {
        return String::new();
    }
    let upto = line.max(1) as usize;
    let mut stack: Vec<String> = Vec::new();
    // D2 的保留字块（`classes: { … }`）不是作用域，跳过去
    let mut skipped: i32 = 0;
    // D2 块字符串（`x: |md … |`）里的正文不是结构：`end` / `}` 不能弹掉真实容器
    // （审计 2026-12-07 CC-40）。与 palette / formatter / lint / outline 共用同一状态机。
    let mut blocks = crate::d2syntax::BlockStrings::new();

    for (idx, raw) in body.lines().take(upto).enumerate() {
        // 光标所在行上的 end 不弹栈（见上）
        let on_caret_line = idx + 1 == upto;
        if format == FormatId::D2 {
            match blocks.step(raw) {
                // 内容行整行跳过；开块行只留声明部分（`x: |md` → `x:`）
                crate::d2syntax::BlockLine::Content => continue,
                crate::d2syntax::BlockLine::Open => {
                    let text = crate::d2syntax::block_string_decl(raw).trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    let net = text.matches('{').count() as i32 - text.matches('}').count() as i32;
                    if skipped > 0 {
                        skipped += net;
                    } else if let Some(name) = crate::d2syntax::container_name(&text) {
                        if crate::d2syntax::is_keyword(&name) {
                            skipped += net;
                        } else {
                            stack.push(name);
                        }
                    }
                    continue;
                }
                crate::d2syntax::BlockLine::Structure => {}
            }
        }
        let text = raw.trim();
        if text.is_empty() || text.starts_with("//") || text.starts_with('#') || text.starts_with("%%") {
            continue;
        }
        let net = text.matches('{').count() as i32 - text.matches('}').count() as i32;
        if format == FormatId::D2 && skipped > 0 {
            skipped += net;
            continue;
        }
        match format {
            FormatId::Mermaid => {
                if let Some(rest) = text.strip_prefix("subgraph") {
                    let name = rest.trim();
                    stack.push(if name.is_empty() { "(匿名)".into() } else { name.to_string() });
                } else if text == "end" && !on_caret_line {
                    stack.pop();
                }
            }
            FormatId::Dot => {
                if let Some(rest) = text.strip_prefix("subgraph") {
                    // `subgraph cluster_x {` / `subgraph name` / `subgraph {`
                    let name = rest
                        .trim()
                        .trim_end_matches('{')
                        .trim()
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    stack.push(if name.is_empty() { "(匿名)".into() } else { name.to_string() });
                } else if text == "}" && !on_caret_line {
                    stack.pop();
                }
            }
            FormatId::D2 => {
                // 容器形如 `集成层: {`（一层花括号 = 一层作用域）
                if let Some(name) = crate::d2syntax::container_name(&text) {
                    if crate::d2syntax::is_keyword(&name) {
                        skipped += net;
                    } else {
                        stack.push(name);
                    }
                } else if text == "}" && !on_caret_line {
                    stack.pop();
                }
            }
            FormatId::PlantUml => {
                // package / namespace / rectangle 等分组块：`package "名" {`（一层花括号 = 一层作用域）
                let first = text.split_whitespace().next().unwrap_or("");
                if matches!(
                    first.to_ascii_lowercase().as_str(),
                    "package" | "namespace" | "rectangle" | "folder" | "frame" | "cloud" | "node" | "artifact"
                ) && text.contains('{')
                {
                    let name = text
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .trim_matches('"')
                        .trim_end_matches('{')
                        .trim();
                    stack.push(if name.is_empty() { "(匿名)".into() } else { name.to_string() });
                } else if text == "}" && !on_caret_line {
                    stack.pop();
                }
            }
            _ => {}
        }
    }

    stack.pop().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MMD: &str = "flowchart TD\n    A --> B\n    subgraph 风控\n        L --> M\n        M --> N\n    end\n    C --> D\n";

    #[test]
    fn mermaid_scope_is_empty_outside_subgraph() {
        assert_eq!(current_scope(FormatId::Mermaid, MMD, 2), "");
        assert_eq!(current_scope(FormatId::Mermaid, MMD, 7), "", "end 之后应出作用域");
    }

    #[test]
    fn mermaid_scope_covers_subgraph_body_and_its_own_line() {
        for line in [3, 4, 5, 6] {
            assert_eq!(current_scope(FormatId::Mermaid, MMD, line), "风控", "第 {line} 行应在风控内");
        }
    }

    #[test]
    fn mermaid_nested_subgraphs_return_innermost() {
        let src = "flowchart TD\n subgraph 外\n  subgraph 内\n   A --> B\n  end\n end\n";
        assert_eq!(current_scope(FormatId::Mermaid, src, 4), "内");
        assert_eq!(current_scope(FormatId::Mermaid, src, 6), "外");
    }

    #[test]
    fn dot_cluster_scope_works_with_braces_on_the_same_line() {
        let src = "digraph G {\n  subgraph cluster_local {\n    a -> b;\n  }\n  c -> d;\n}\n";
        assert_eq!(current_scope(FormatId::Dot, src, 3), "cluster_local");
        assert_eq!(current_scope(FormatId::Dot, src, 5), "");
    }

    #[test]
    fn d2_container_scope_ignores_keyword_blocks() {
        let src = "direction: right\n集成层: {\n  网关 -> 数据库\n}\nclasses: {\n  danger: { fill: \"#f00\" }\n}\n";
        assert_eq!(current_scope(FormatId::D2, src, 3), "集成层");
        assert_eq!(current_scope(FormatId::D2, src, 2), "集成层", "容器自己那一行就算在内");
        assert_eq!(current_scope(FormatId::D2, src, 5), "", "classes 不是作用域");
        assert_eq!(current_scope(FormatId::D2, src, 8), "", "整个块结束后应出作用域");
    }

    /// 审计 CC-40：块字符串正文里的 `end` / `}` 不能弹掉真实容器。
    #[test]
    fn d2_scope_ignores_block_string_content() {
        // outer 容器里有个块字符串，正文含 end 与 }，收尾 | 之后仍在 outer 内
        let src = "outer: {\nx: |md\nend\n}\n|\ny: 2\n}\nz: 3\n";
        assert_eq!(current_scope(FormatId::D2, src, 3), "outer", "块内容行仍在容器内");
        assert_eq!(current_scope(FormatId::D2, src, 4), "outer", "正文里的 }} 不弹栈");
        assert_eq!(current_scope(FormatId::D2, src, 5), "outer", "收尾 | 行仍在容器内");
        assert_eq!(current_scope(FormatId::D2, src, 6), "outer", "块结束后 y 仍在 outer 内");
        assert_eq!(current_scope(FormatId::D2, src, 8), "", "容器收尾 }} 之后出作用域");
    }

    /// 审计 CC-1 / CC-40：`|code java` 块里的花括号不影响作用域。
    #[test]
    fn d2_scope_ignores_code_java_braces() {
        let src = "outer: {\nx: |code java\n    if (a) { b(); }\n|\ny: 2\n}\nz: 3\n";
        assert_eq!(current_scope(FormatId::D2, src, 3), "outer");
        assert_eq!(current_scope(FormatId::D2, src, 5), "outer");
        assert_eq!(current_scope(FormatId::D2, src, 7), "", "容器结束后出作用域");
    }

    #[test]
    fn canvas_formats_never_report_scope() {
        assert_eq!(current_scope(FormatId::Drawio, "<mxfile/>", 1), "");
        assert_eq!(current_scope(FormatId::Excalidraw, "{}", 1), "");
    }

    #[test]
    fn line_beyond_end_of_file_does_not_panic() {
        assert_eq!(current_scope(FormatId::Mermaid, MMD, 999), "");
    }

    #[test]
    fn plantuml_scope_tracks_package_blocks() {
        let src = "@startuml\npackage \"核心\" {\n  class A\n}\nclass B\n@enduml\n";
        assert_eq!(current_scope(FormatId::PlantUml, src, 2), "核心", "package 行本身算在内");
        assert_eq!(current_scope(FormatId::PlantUml, src, 3), "核心");
        assert_eq!(current_scope(FormatId::PlantUml, src, 4), "核心", "收尾 }} 行仍算在内");
        assert_eq!(current_scope(FormatId::PlantUml, src, 5), "", "块外出作用域");
    }
}
